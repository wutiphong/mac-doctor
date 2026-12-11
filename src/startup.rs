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

// ------------------------------------------------------------------ details view

/// Colour hint for a details row; `ui` maps it to the theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Muted,
    Accent,
    Ok,
    Warn,
    Err,
}

/// One row of the scrollable details view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DRow {
    Heading(String),
    Kv {
        indent: usize,
        key: String,
        val: String,
        tone: Tone,
    },
    Text {
        indent: usize,
        text: String,
        tone: Tone,
    },
    Blank,
}

/// A line of `launchctl print` output: `key = value`, `key => value`, `key = {` or a bare item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrintLine {
    pub depth: usize,
    pub key: Option<String>,
    pub val: Option<String>,
    pub open: bool,
}

/// Parse `launchctl print` output (tab-indented, `{ }` blocks). Empty lines become `None`.
pub fn parse_print(out: &str) -> Vec<Option<PrintLine>> {
    let mut v = Vec::new();
    for raw in out.lines() {
        let depth = raw.chars().take_while(|c| *c == '\t').count();
        let t = raw.trim();
        if t.is_empty() {
            v.push(None);
            continue;
        }
        if t == "}" {
            continue;
        }
        let (body, open) = match t.strip_suffix('{') {
            Some(b) => (b.trim_end(), true),
            None => (t, false),
        };
        let split = body
            .split_once(" => ")
            .or_else(|| body.split_once(" = "))
            .or_else(|| body.strip_suffix(" =").map(|k| (k, "")))
            .or_else(|| body.strip_suffix(" =>").map(|k| (k, "")));
        let (key, val) = match split {
            Some((k, v)) => (Some(k.trim().to_string()), Some(v.trim().to_string())),
            None if open => (Some(body.to_string()), None),
            None => (None, Some(body.to_string())),
        };
        v.push(Some(PrintLine {
            depth,
            key,
            val: val.filter(|s| !s.is_empty()),
            open,
        }));
    }
    v
}

fn tone_for(key: &str, val: &str) -> Tone {
    match key {
        "state" if val == "running" => Tone::Ok,
        "state" => Tone::Warn,
        "last exit code" if val == "0" || val.contains("never exited") => Tone::Ok,
        "last exit code" => Tone::Err,
        "last terminating signal" => Tone::Err,
        "pid" => Tone::Accent,
        _ => Tone::Normal,
    }
}

/// Fields worth seeing first, in this order (top level of `launchctl print`).
const SUMMARY_KEYS: &[&str] = &[
    "state",
    "pid",
    "last exit code",
    "last terminating signal",
    "runs",
    "properties",
    "spawn type",
    "type",
    "domain",
    "working directory",
    "stdout path",
    "stderr path",
];

fn plist_rows(v: &plist::Value, indent: usize, key: &str, rows: &mut Vec<DRow>) {
    match v {
        plist::Value::Dictionary(d) => {
            if !key.is_empty() {
                rows.push(DRow::Text {
                    indent,
                    text: key.to_string(),
                    tone: Tone::Accent,
                });
            }
            let ind = if key.is_empty() { indent } else { indent + 2 };
            for (k, v) in d {
                plist_rows(v, ind, k, rows);
            }
        }
        plist::Value::Array(a) => {
            rows.push(DRow::Text {
                indent,
                text: key.to_string(),
                tone: Tone::Accent,
            });
            for (i, v) in a.iter().enumerate() {
                plist_rows(v, indent + 2, &format!("[{}]", i), rows);
            }
        }
        other => {
            let val = match other {
                plist::Value::String(s) => s.clone(),
                plist::Value::Boolean(b) => b.to_string(),
                plist::Value::Integer(i) => i.to_string(),
                plist::Value::Real(r) => r.to_string(),
                plist::Value::Date(d) => format!("{:?}", d),
                plist::Value::Data(d) => format!("<{} bytes>", d.len()),
                _ => "?".into(),
            };
            rows.push(DRow::Kv {
                indent,
                key: key.to_string(),
                val,
                tone: Tone::Normal,
            });
        }
    }
}

impl StartupItem {
    /// `gui/<uid>/<label>` or `system/<label>`.
    pub fn target(&self, uid: u32) -> String {
        format!("{}/{}", self.domain(uid), self.label)
    }

    /// Rows for the details view, built from `print` (output of `launchctl print <target>`,
    /// or `Err(message)` when launchd doesn't have the service loaded).
    pub fn detail_rows(&self, uid: u32, print: Result<&str, &str>) -> Vec<DRow> {
        let kv = |key: &str, val: String, tone| DRow::Kv {
            indent: 0,
            key: key.into(),
            val,
            tone,
        };
        let mut rows = vec![DRow::Heading("Summary".into())];
        rows.push(kv("label", self.label.clone(), Tone::Accent));
        rows.push(kv(
            "status",
            self.status().into(),
            match self.status() {
                "running" => Tone::Ok,
                "disabled" => Tone::Muted,
                _ => Tone::Normal,
            },
        ));
        rows.push(kv("scope", self.scope.as_str().into(), Tone::Normal));
        rows.push(kv("target", self.target(uid), Tone::Normal));
        rows.push(kv("plist", self.plist.clone(), Tone::Normal));
        if self.orphaned() {
            rows.push(kv(
                "program",
                format!("{}  (missing!)", self.program),
                Tone::Err,
            ));
        } else if !self.program.is_empty() {
            rows.push(kv("program", self.program.clone(), Tone::Normal));
        }
        if self.managed {
            rows.push(kv(
                "managed",
                "company-managed security software - leave it alone".into(),
                Tone::Warn,
            ));
        }
        match print {
            Ok(out) => {
                let lines = parse_print(out);
                let top: Vec<&PrintLine> = lines
                    .iter()
                    .flatten()
                    .filter(|l| l.depth == 1 && !l.open)
                    .collect();
                for k in SUMMARY_KEYS {
                    if let Some(l) = top.iter().find(|l| l.key.as_deref() == Some(k)) {
                        let val = l.val.clone().unwrap_or_default();
                        rows.push(kv(k, val.clone(), tone_for(k, &val)));
                    }
                }
                // arguments block -> one line
                if let Some(i) = lines.iter().position(|l| {
                    l.as_ref().is_some_and(|l| {
                        l.depth == 1 && l.open && l.key.as_deref() == Some("arguments")
                    })
                }) {
                    let args: Vec<String> = lines[i + 1..]
                        .iter()
                        .map_while(|l| l.as_ref().filter(|l| l.depth == 2 && l.key.is_none()))
                        .filter_map(|l| l.val.clone())
                        .collect();
                    if !args.is_empty() {
                        rows.push(kv("arguments", args.join(" "), Tone::Normal));
                    }
                }
                rows.push(DRow::Blank);
                rows.push(DRow::Heading(format!(
                    "launchctl print {}",
                    self.target(uid)
                )));
                let mut prev_blank = true;
                for l in lines {
                    match l {
                        None => {
                            if !prev_blank {
                                rows.push(DRow::Blank);
                            }
                            prev_blank = true;
                        }
                        Some(l) if l.depth == 0 => {}
                        Some(l) => {
                            prev_blank = false;
                            let indent = (l.depth - 1) * 2;
                            match (l.key, l.val) {
                                (Some(k), None) if l.open => rows.push(DRow::Text {
                                    indent,
                                    text: k,
                                    tone: Tone::Accent,
                                }),
                                (Some(k), v) => {
                                    let v = v.unwrap_or_default();
                                    let tone = if l.depth == 1 {
                                        tone_for(&k, &v)
                                    } else {
                                        Tone::Normal
                                    };
                                    rows.push(DRow::Kv {
                                        indent,
                                        key: k.trim_matches('"').to_string(),
                                        val: v.trim_matches('"').to_string(),
                                        tone,
                                    });
                                }
                                (None, v) => rows.push(DRow::Text {
                                    indent,
                                    text: v.unwrap_or_default(),
                                    tone: Tone::Normal,
                                }),
                            }
                        }
                    }
                }
            }
            Err(msg) => {
                rows.push(DRow::Blank);
                rows.push(DRow::Text {
                    indent: 0,
                    text: format!(
                        "Not loaded in launchd ({}). Disabled, or not started yet.",
                        msg.lines().next().unwrap_or("").trim()
                    ),
                    tone: Tone::Warn,
                });
                rows.push(DRow::Blank);
                rows.push(DRow::Heading(format!("Plist {}", self.plist)));
                match plist::Value::from_file(&self.plist) {
                    Ok(v) => plist_rows(&v, 0, "", &mut rows),
                    Err(e) => rows.push(DRow::Text {
                        indent: 0,
                        text: format!("Cannot read plist: {}", e),
                        tone: Tone::Err,
                    }),
                }
            }
        }
        rows
    }

    /// Run `launchctl print` (read-only) and build the details rows.
    pub fn details(&self, uid: u32) -> Vec<DRow> {
        let argv = vec!["launchctl".to_string(), "print".into(), self.target(uid)];
        let (ok, out) = util::output_all(&argv);
        if ok {
            self.detail_rows(uid, Ok(&out))
        } else {
            self.detail_rows(uid, Err(&out))
        }
    }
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

    #[test]
    fn parses_launchctl_print() {
        let out = "gui/502/com.x.helper = {\n\tactive count = 4\n\tstate = running\n\n\tprogram = /Applications/X.app/x\n\targuments = {\n\t\t/Applications/X.app/x\n\t\t--bg\n\t}\n\n\tenvironment = {\n\t\tXPC_SERVICE_NAME => com.x.helper\n\t}\n\tpid = 1108\n\tlast exit code = 78: EX_CONFIG\n}\n";
        let it = StartupItem {
            label: "com.x.helper".into(),
            plist: "/Library/LaunchAgents/com.x.helper.plist".into(),
            scope: Scope::Global,
            program: "/Applications/X.app/x".into(),
            program_exists: true,
            run_at_load: true,
            keep_alive: false,
            disabled: false,
            pid: Some(1108),
            managed: false,
        };
        assert_eq!(it.target(502), "gui/502/com.x.helper");
        let rows = it.detail_rows(502, Ok(out));
        let find = |k: &str| {
            rows.iter().find_map(|r| match r {
                DRow::Kv { key, val, tone, .. } if key == k => Some((val.clone(), *tone)),
                _ => None,
            })
        };
        assert_eq!(find("state"), Some(("running".into(), Tone::Ok)));
        assert_eq!(find("pid"), Some(("1108".into(), Tone::Accent)));
        assert_eq!(find("last exit code").unwrap().1, Tone::Err);
        assert_eq!(find("arguments").unwrap().0, "/Applications/X.app/x --bg");
        assert_eq!(find("XPC_SERVICE_NAME").unwrap().0, "com.x.helper");
        assert!(rows.contains(&DRow::Text {
            indent: 0,
            text: "environment".into(),
            tone: Tone::Accent
        }));
        // not loaded: falls back to the plist (missing here -> error row, no panic)
        let rows = it.detail_rows(502, Err("Could not find service"));
        assert!(rows.iter().any(|r| matches!(
            r,
            DRow::Text {
                tone: Tone::Warn,
                ..
            }
        )));
    }
}
