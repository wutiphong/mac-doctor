//! Launch agents and daemons: list, enable/disable (reversible), remove user agents.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::managed;
use crate::safety::Ctx;
use crate::util::{self, Cmd};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    /// ~/Library/LaunchAgents
    User,
    /// /Library/LaunchAgents (installed by apps, run in every user's session)
    Global,
    /// /Library/LaunchDaemons (run as root)
    Daemon,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Global => "agent",
            Scope::Daemon => "daemon",
        }
    }
}

#[derive(Clone, Debug)]
pub struct StartupItem {
    pub label: String,
    pub plist: String,
    pub scope: Scope,
    pub program: String,
    pub program_exists: bool,
    pub run_at_load: bool,
    pub keep_alive: bool,
    pub disabled: bool,
    pub pid: Option<i32>,
    pub managed: bool,
}

impl StartupItem {
    pub fn orphaned(&self) -> bool {
        !self.program.is_empty() && !self.program_exists
    }

    pub fn status(&self) -> &'static str {
        if self.disabled {
            "disabled"
        } else if self.pid.is_some() {
            "running"
        } else {
            "enabled"
        }
    }

    fn domain(&self, uid: u32) -> String {
        match self.scope {
            Scope::Daemon => "system".into(),
            _ => format!("gui/{}", uid),
        }
    }

    pub fn needs_sudo(&self) -> bool {
        self.scope == Scope::Daemon
    }

    /// Commands to disable (stop + keep from starting) or enable (+ start).
    pub fn toggle_cmds(&self, uid: u32) -> Vec<Cmd> {
        let dom = self.domain(uid);
        let target = format!("{}/{}", dom, self.label);
        let sudo = self.needs_sudo();
        if self.disabled {
            vec![
                Cmd::new(
                    "Enable at login/boot",
                    &["launchctl", "enable", &target],
                    sudo,
                ),
                Cmd::new(
                    "Start it now",
                    &["launchctl", "bootstrap", &dom, &self.plist],
                    sudo,
                ),
            ]
        } else {
            vec![
                Cmd::new(
                    "Disable at login/boot",
                    &["launchctl", "disable", &target],
                    sudo,
                ),
                Cmd::new("Stop it now", &["launchctl", "bootout", &target], sudo),
            ]
        }
    }
}

fn plist_info(path: &str) -> Option<(String, String, bool, bool, bool)> {
    let v = plist::Value::from_file(path).ok()?;
    let d = v.as_dictionary()?;
    let label = d.get("Label")?.as_string()?.to_string();
    let program = d
        .get("Program")
        .and_then(|p| p.as_string())
        .or_else(|| {
            d.get("ProgramArguments")
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
                .and_then(|p| p.as_string())
        })
        .unwrap_or("")
        .to_string();
    let run_at_load = d
        .get("RunAtLoad")
        .and_then(|b| b.as_boolean())
        .unwrap_or(false);
    let keep_alive = match d.get("KeepAlive") {
        Some(plist::Value::Boolean(b)) => *b,
        Some(plist::Value::Dictionary(_)) => true,
        _ => false,
    };
    let disabled = d
        .get("Disabled")
        .and_then(|b| b.as_boolean())
        .unwrap_or(false);
    Some((label, program, run_at_load, keep_alive, disabled))
}

/// `launchctl print-disabled <domain>` -> label -> disabled
pub fn parse_disabled(out: &str) -> HashMap<String, bool> {
    let mut m = HashMap::new();
    for line in out.lines() {
        let l = line.trim();
        if let Some((k, v)) = l.split_once("=>") {
            let k = k.trim().trim_matches('"').to_string();
            let v = v.trim();
            m.insert(k, v == "disabled" || v == "true");
        }
    }
    m
}

/// `launchctl list` (PID Status Label) -> label -> pid
pub fn parse_list(out: &str) -> HashMap<String, i32> {
    let mut m = HashMap::new();
    for line in out.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 3
            && let Ok(pid) = f[0].parse::<i32>()
        {
            m.insert(f[2].to_string(), pid);
        }
    }
    m
}

/// `launchctl print system` services block: "pid status label" (pid 0 = not running)
pub fn parse_print_services(out: &str) -> HashMap<String, i32> {
    let mut m = HashMap::new();
    let mut inside = false;
    for line in out.lines() {
        let l = line.trim();
        if l == "services = {" {
            inside = true;
            continue;
        }
        if inside {
            if l == "}" {
                break;
            }
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() >= 3
                && let Ok(pid) = f[0].parse::<i32>()
                && pid > 0
            {
                m.insert(f[f.len() - 1].to_string(), pid);
            }
        }
    }
    m
}

fn program_exists(p: &str) -> bool {
    if p.is_empty() {
        return true;
    }
    if p.starts_with('/') {
        Path::new(p).exists()
    } else {
        util::which(p).is_some()
    }
}

pub fn scan(ctx: &Ctx, uid: u32) -> Vec<StartupItem> {
    let gui = format!("gui/{}", uid);
    let disabled = util::output(&["launchctl", "print-disabled", &gui])
        .map(|o| parse_disabled(&o))
        .unwrap_or_default();
    let sys_disabled = util::output(&["launchctl", "print-disabled", "system"])
        .map(|o| parse_disabled(&o))
        .unwrap_or_default();
    let running = util::output(&["launchctl", "list"])
        .map(|o| parse_list(&o))
        .unwrap_or_default();
    let sys_running = util::output(&["launchctl", "print", "system"])
        .map(|o| parse_print_services(&o))
        .unwrap_or_default();

    let mut items = Vec::new();
    for (dir, scope) in [
        (ctx.lib("LaunchAgents"), Scope::User),
        ("/Library/LaunchAgents".to_string(), Scope::Global),
        ("/Library/LaunchDaemons".to_string(), Scope::Daemon),
    ] {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.filter_map(Result::ok) {
            let p = e.path().to_string_lossy().into_owned();
            if !p.ends_with(".plist") {
                continue;
            }
            let Some((label, program, run_at_load, keep_alive, plist_disabled)) = plist_info(&p)
            else {
                continue;
            };
            let (dis_map, run_map) = if scope == Scope::Daemon {
                (&sys_disabled, &sys_running)
            } else {
                (&disabled, &running)
            };
            let disabled = dis_map.get(&label).copied().unwrap_or(plist_disabled);
            let pid = run_map.get(&label).copied();
            items.push(StartupItem {
                managed: managed::is_managed_id(&label) || managed::is_managed_name(&program),
                program_exists: program_exists(&program),
                label,
                plist: p,
                scope,
                program,
                run_at_load,
                keep_alive,
                disabled,
                pid,
            });
        }
    }
    items.sort_by_key(|a| (a.scope as u8, a.label.to_lowercase()));
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_launchctl() {
        let d = parse_disabled(
            "\tdisabled services = {\n\t\t\"com.a\" => enabled\n\t\t\"com.b\" => disabled\n\t\t\"com.c\" => true\n\t}\n",
        );
        assert_eq!(d.get("com.a"), Some(&false));
        assert_eq!(d.get("com.b"), Some(&true));
        assert_eq!(d.get("com.c"), Some(&true));
        let l = parse_list("PID\tStatus\tLabel\n-\t0\tcom.x\n123\t0\tcom.y\n");
        assert_eq!(l.get("com.y"), Some(&123));
        assert!(!l.contains_key("com.x"));
        let s = parse_print_services(
            "system = {\n\tservices = {\n\t\t       0      - \tcom.a\n\t\t     344      - \tcom.b\n\t}\n",
        );
        assert_eq!(s.get("com.b"), Some(&344));
        assert!(!s.contains_key("com.a"));
    }

    #[test]
    fn toggle_uses_right_domain_and_sudo() {
        let mut it = StartupItem {
            label: "com.x".into(),
            plist: "/Library/LaunchDaemons/com.x.plist".into(),
            scope: Scope::Daemon,
            program: String::new(),
            program_exists: true,
            run_at_load: true,
            keep_alive: false,
            disabled: false,
            pid: None,
            managed: false,
        };
        let c = it.toggle_cmds(501);
        assert!(c.iter().all(|c| c.sudo));
        assert_eq!(c[0].display(), "sudo launchctl disable system/com.x");
        it.scope = Scope::User;
        it.disabled = true;
        let c = it.toggle_cmds(501);
        assert!(c.iter().all(|c| !c.sudo));
        assert_eq!(c[0].display(), "launchctl enable gui/501/com.x");
    }
}
