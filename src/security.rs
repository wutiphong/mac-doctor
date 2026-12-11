//! Security health checks: XProtect definitions and suspicious launch items (adware hints).
//!
//! Not an antivirus: it points at things worth a look and never removes anything itself.
//! Removing goes through the Startup tab (bootout + Trash, own agents only).

use crate::startup::StartupItem;
use crate::util;

/// Older definitions than this: background security updates are probably off.
pub const XPROTECT_MAX_DAYS: i64 = 60;

/// Substrings of labels / programs used by common macOS adware and PUP families.
const ADWARE: &[&str] = &[
    "pirrit",
    "bundlore",
    "adload",
    "shlayer",
    "genieo",
    "vsearch",
    "conduit",
    "mackeeper",
    "searchmine",
    "searchbaron",
    "mughthesec",
    "crossrider",
    "installmac",
    "spigot",
    "advancedmaccleaner",
    "maccleanup",
    "mycouponize",
    "searchpulse",
];

/// Folders programs are not normally run from.
const ODD_DIRS: &[&str] = &[
    "/tmp/",
    "/private/tmp/",
    "/var/tmp/",
    "/private/var/tmp/",
    "/Users/Shared/",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub label: String,
    pub plist: String,
    pub why: String,
}

/// Why a launch item looks suspicious (None = nothing found). `signed` reports whether the
/// program is code-signed (None = unknown / not checked).
pub fn judge(label: &str, program: &str, signed: Option<bool>) -> Option<String> {
    let l = format!("{} {}", label, program).to_ascii_lowercase();
    if let Some(a) = ADWARE.iter().find(|a| l.contains(*a)) {
        return Some(format!("name matches known adware \"{}\"", a));
    }
    if ODD_DIRS.iter().any(|d| program.starts_with(d)) {
        return Some("runs from a temporary / shared folder".into());
    }
    if program
        .split('/')
        .any(|c| c.len() > 1 && c.starts_with('.') && c != "..")
    {
        return Some("runs from a hidden folder".into());
    }
    if signed == Some(false) {
        return Some("program is not code-signed".into());
    }
    None
}

/// `codesign -v`: Some(false) only for "not signed at all"; other failures are unknown.
fn signed(program: &str) -> Option<bool> {
    let (ok, out) = util::output_all(&["/usr/bin/codesign".into(), "-v".into(), program.into()]);
    if ok {
        Some(true)
    } else if out.contains("not signed at all") {
        Some(false)
    } else {
        None
    }
}

/// Launch agents/daemons worth a look. Apple's and company-managed ones are skipped.
pub fn suspicious(items: &[StartupItem]) -> Vec<Finding> {
    items
        .iter()
        .filter(|i| !i.managed && !i.label.starts_with("com.apple."))
        .filter_map(|i| {
            let sig = if i.program_exists && i.program.starts_with('/') {
                signed(&i.program)
            } else {
                None
            };
            judge(&i.label, &i.program, sig).map(|why| Finding {
                label: i.label.clone(),
                plist: i.plist.clone(),
                why,
            })
        })
        .collect()
}

/// `xprotect version` -> (version, install date as days since epoch).
pub fn parse_xprotect(out: &str) -> Option<(String, Option<i64>)> {
    // "Version: 5377 Installed: 2026-11-21 00:53:18 +0000"
    let v = out
        .split("Version:")
        .nth(1)?
        .split_whitespace()
        .next()?
        .to_string();
    let d = out
        .split("Installed:")
        .nth(1)
        .and_then(util::parse_date_days);
    Some((v, d))
}

/// XProtect version and age in days: `xprotect version`, else the bundle's Info.plist.
pub fn xprotect() -> Option<(String, Option<i64>)> {
    if let Some(r) = util::output(&["/usr/bin/xprotect", "version"])
        .as_deref()
        .and_then(parse_xprotect)
    {
        return Some(r);
    }
    let p = "/Library/Apple/System/Library/CoreServices/XProtect.bundle/Contents/Info.plist";
    let v = plist::Value::from_file(p).ok()?;
    let ver = v
        .as_dictionary()?
        .get("CFBundleShortVersionString")?
        .as_string()?
        .to_string();
    use std::os::unix::fs::MetadataExt;
    let days = std::fs::metadata(p).ok().map(|m| m.mtime() / 86400);
    Some((ver, days))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judging() {
        assert!(
            judge(
                "com.pcv.hlpramc",
                "/Users/a/Library/Application Support/.hidden/x",
                None
            )
            .unwrap()
            .contains("hidden")
        );
        assert!(
            judge("com.foo", "/private/tmp/run", Some(true))
                .unwrap()
                .contains("temporary")
        );
        assert!(
            judge("com.Pirrit.agent", "/x", Some(true))
                .unwrap()
                .contains("pirrit")
        );
        assert!(
            judge("com.foo", "/Applications/Foo.app/x", Some(false))
                .unwrap()
                .contains("signed")
        );
        assert_eq!(
            judge(
                "com.foo",
                "/Applications/Foo.app/Contents/MacOS/x",
                Some(true)
            ),
            None
        );
        assert_eq!(judge("com.foo", "/a/../b", None), None);
    }

    #[test]
    fn xprotect_line() {
        let (v, d) =
            parse_xprotect("Version: 5377 Installed: 2026-11-21 00:53:18 +0000\n").unwrap();
        assert_eq!(v, "5377");
        assert_eq!(d, Some(util::days_from_civil(2026, 11, 21)));
        assert!(parse_xprotect("usage: xprotect").is_none());
    }
}
