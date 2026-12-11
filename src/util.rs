//! Small shared helpers: size formatting, command execution, dates.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn hsize_kb(kb: Option<u64>) -> String {
    let Some(kb) = kb else { return "...".into() };
    let units = ["KB", "MB", "GB", "TB"];
    let mut v = kb as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 3 {
        v /= 1024.0;
        i += 1;
    }
    if i < 2 {
        format!("{:.0} {}", v, units[i])
    } else {
        format!("{:.1} {}", v, units[i])
    }
}

pub fn hbytes(b: u64) -> String {
    hsize_kb(Some(b / 1024))
}

pub fn which(bin: &str) -> Option<PathBuf> {
    if bin.contains('/') {
        let p = PathBuf::from(bin);
        return is_exec(&p).then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|p| is_exec(p))
}

/// Where commands run through sudo are looked up: never the user's PATH, whose directories
/// (e.g. /opt/homebrew/bin) are user-writable and would let anything planted there run as root.
const SYSTEM_PATH: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
pub const SUDO: &str = "/usr/bin/sudo";

pub fn which_system(bin: &str) -> Option<PathBuf> {
    if bin.contains('/') {
        return which(bin);
    }
    SYSTEM_PATH
        .iter()
        .map(|d| Path::new(d).join(bin))
        .find(|p| is_exec(p))
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Run a command and return its stdout (even when it exits non-zero). None if it can't start.
pub fn output(argv: &[&str]) -> Option<String> {
    let out = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run a command; returns (success, stdout+stderr).
pub fn output_all(argv: &[String]) -> (bool, String) {
    match Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(&crate::safety::ctx().home)
        .stdin(Stdio::null())
        .output()
    {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            (o.status.success(), s)
        }
        Err(e) => (false, e.to_string()),
    }
}

/// A panic on a background thread (sampler, scanner, rayon job): shown in the TUI instead of
/// tearing the terminal down while the main loop keeps running.
pub static BG_PANIC: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Clears a "busy" flag when dropped, so a panicking worker can't leave it stuck at true.
pub struct ClearOnDrop(pub std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Start time + executable of a pid (any user's process), used to make sure a pid still
/// names the process the user confirmed (pids are reused).
pub fn proc_ident(pid: u32) -> Option<String> {
    let out = output(&["/bin/ps", "-o", "lstart=,comm=", "-p", &pid.to_string()])?;
    let s = out.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Replace control characters (ESC, CR, OSC/CSI introducers...) with visible escapes before
/// printing untrusted text (file names, labels) to the real terminal.
pub fn printable(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            out.push_str(&c.escape_default().to_string());
        } else {
            out.push(c);
        }
    }
    out
}

pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

pub fn tilde_with(home: &str, p: &str) -> String {
    if p == home {
        "~".into()
    } else if let Some(rest) = p.strip_prefix(home).filter(|r| r.starts_with('/')) {
        format!("~{}", rest)
    } else {
        p.to_string()
    }
}

pub fn oneline(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Parse the leading "YYYY-MM-DD" of a string into days since epoch.
pub fn parse_date_days(s: &str) -> Option<i64> {
    let s = s.trim();
    let mut it = s.get(..10)?.split('-');
    let y = it.next()?.parse().ok()?;
    let m = it.next()?.parse().ok()?;
    let d = it.next()?.parse().ok()?;
    Some(days_from_civil(y, m, d))
}

pub fn fmt_date(secs: u64) -> String {
    let (y, m, d) = civil_from_days((secs / 86400) as i64);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

pub fn fmt_duration(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 {
        format!("{}d {}h", d, h)
    } else if h > 0 {
        format!("{}h {}m", h, m)
    } else {
        format!("{}m", m)
    }
}

pub fn timestamp() -> String {
    let s = now_secs();
    let local = s as i64 + local_offset_secs();
    let (y, m, d) = civil_from_days(local.div_euclid(86400));
    let t = local.rem_euclid(86400);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}",
        y,
        m,
        d,
        t / 3600,
        t % 3600 / 60
    )
}

pub fn local_offset_secs() -> i64 {
    unsafe {
        let t: libc::time_t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            0
        } else {
            tm.tm_gmtoff
        }
    }
}

/// A command the user approves before it runs. `sudo` commands always run in the real
/// terminal (TUI suspended) so sudo can ask for the password.
#[derive(Clone, Debug)]
pub struct Cmd {
    pub label: String,
    pub argv: Vec<String>,
    pub sudo: bool,
}

impl Cmd {
    pub fn new(label: &str, argv: &[&str], sudo: bool) -> Cmd {
        Cmd {
            label: label.into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            sudo,
        }
    }

    /// A fixed shell snippet (never built from untrusted input).
    pub fn sh(label: &str, script: &str, sudo: bool) -> Cmd {
        Cmd::new(label, &["/bin/sh", "-c", script], sudo)
    }

    pub fn display(&self) -> String {
        let body = if self.argv.len() == 3 && self.argv[0] == "/bin/sh" && self.argv[1] == "-c" {
            if self.sudo {
                format!("sh -c {}", shell_quote(&self.argv[2]))
            } else {
                self.argv[2].clone()
            }
        } else {
            self.argv
                .iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" ")
        };
        if self.sudo {
            format!("sudo {}", body)
        } else {
            body
        }
    }

    pub fn available(&self) -> bool {
        if self.sudo {
            which_system(&self.argv[0]).is_some()
        } else {
            which(&self.argv[0]).is_some()
        }
    }

    /// argv to execute. sudo commands use /usr/bin/sudo and a program from the system
    /// directories only; a sudo command whose program is not there is not run (`None`).
    pub fn full_argv(&self) -> Option<Vec<String>> {
        if !self.sudo {
            return Some(self.argv.clone());
        }
        let prog = which_system(&self.argv[0])?;
        let mut v = vec![SUDO.to_string(), prog.to_string_lossy().into_owned()];
        v.extend(self.argv[1..].iter().cloned());
        Some(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(hsize_kb(None), "...");
        assert_eq!(hsize_kb(Some(512)), "512 KB");
        assert_eq!(hsize_kb(Some(2048)), "2 MB");
        assert_eq!(hsize_kb(Some(3 * 1024 * 1024 / 2)), "1.5 GB");
    }

    #[test]
    fn dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(
            civil_from_days(days_from_civil(2026, 12, 11)),
            (2026, 12, 11)
        );
        assert_eq!(
            parse_date_days("2026-11-18 03:37:34 +0000"),
            Some(days_from_civil(2026, 11, 18))
        );
        assert_eq!(parse_date_days("(null)"), None);
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("/a/b"), "/a/b");
        assert_eq!(printable("a\x1b[2Kb\n"), "a\\u{1b}[2Kb\\n");
        assert_eq!(printable("ไทย ok"), "ไทย ok");
        assert_eq!(shell_quote("it's $x"), "'it'\\''s $x'");
        let c = Cmd::new("x", &["launchctl", "disable", "system/a b"], true);
        assert_eq!(c.display(), "sudo launchctl disable 'system/a b'");
        // sudo never resolves through PATH
        assert_eq!(
            c.full_argv().unwrap(),
            vec!["/usr/bin/sudo", "/bin/launchctl", "disable", "system/a b"]
        );
        assert!(
            Cmd::new("x", &["no-such-tool-xyz"], true)
                .full_argv()
                .is_none()
        );
        let plain = Cmd::new("x", &["brew", "update"], false);
        assert_eq!(plain.full_argv().unwrap(), vec!["brew", "update"]);
    }
}
