//! Maintenance > Updates: apps and packages with a newer version.
//!
//! Local sources by default: `brew outdated --greedy` (no auto-update) and `mas outdated` when
//! mas is installed. Sparkle feeds (apps that update themselves) are opt-in: they contact each
//! developer's server, so they are only checked after the user asks (`s`, with a confirm that
//! lists the hosts) or starts with `--check-updates`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::util::{self, Cmd};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Formula,
    Cask,
    Mas(String),
    /// path of the .app
    Sparkle(String),
}

impl Source {
    pub fn as_str(&self) -> &'static str {
        match self {
            Source::Formula => "brew",
            Source::Cask => "brew cask",
            Source::Mas(_) => "App Store",
            Source::Sparkle(_) => "app (Sparkle)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    pub name: String,
    pub installed: String,
    pub latest: String,
    pub source: Source,
    pub pinned: bool,
}

impl Update {
    pub fn key(&self) -> String {
        format!("{}:{}", self.source.as_str(), self.name)
    }

    /// The command that updates it, if it can be updated from here (non-sudo, shown before
    /// it runs). Sparkle apps update from inside the app.
    pub fn cmd(&self) -> Option<Cmd> {
        let label = format!("Update {}", self.name);
        match &self.source {
            _ if self.pinned => None,
            Source::Formula => Some(Cmd::new(&label, &["brew", "upgrade", &self.name], false)),
            Source::Cask => Some(Cmd::new(
                &label,
                &["brew", "upgrade", "--cask", &self.name],
                false,
            )),
            Source::Mas(id) => Some(Cmd::new(&label, &["mas", "upgrade", id], false)),
            Source::Sparkle(_) => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub items: Vec<Update>,
    /// brew / mas checked
    pub local_done: bool,
    /// Sparkle feeds checked (only after opt-in)
    pub sparkle_done: bool,
    pub sparkle_running: bool,
    pub notes: Vec<String>,
}

// ------------------------------------------------------------------ parsers

/// `brew outdated --verbose`: `name (installed[, installed]) < latest` (formula),
/// `name (installed) != latest` (cask), optionally `[pinned at x]`.
pub fn parse_brew(out: &str, cask: bool) -> Vec<Update> {
    let mut v = Vec::new();
    for l in out.lines() {
        let l = l.trim();
        let Some((name, rest)) = l.split_once(" (") else {
            continue;
        };
        let Some((inst, rest)) = rest.split_once(')') else {
            continue;
        };
        let rest = rest.trim();
        let Some(rest) = rest.strip_prefix("<").or_else(|| rest.strip_prefix("!=")) else {
            continue;
        };
        let pinned = rest.contains("[pinned");
        let latest = rest.split('[').next().unwrap_or("").trim().to_string();
        if name.is_empty() || name.contains(' ') || latest.is_empty() {
            continue;
        }
        v.push(Update {
            name: name.to_string(),
            installed: inst
                .split(',')
                .next_back()
                .unwrap_or(inst)
                .trim()
                .to_string(),
            latest,
            source: if cask { Source::Cask } else { Source::Formula },
            pinned,
        });
    }
    v
}

/// `mas outdated`: `497799835 Xcode (15.0 -> 15.1)`
pub fn parse_mas(out: &str) -> Vec<Update> {
    let mut v = Vec::new();
    for l in out.lines() {
        let l = l.trim();
        let Some((id, rest)) = l.split_once(' ') else {
            continue;
        };
        if !id.chars().all(|c| c.is_ascii_digit()) || id.is_empty() {
            continue;
        }
        let Some((name, vers)) = rest.rsplit_once(" (") else {
            continue;
        };
        let Some((a, b)) = vers.trim_end_matches(')').split_once("->") else {
            continue;
        };
        v.push(Update {
            name: name.trim().to_string(),
            installed: a.trim().to_string(),
            latest: b.trim().to_string(),
            source: Source::Mas(id.to_string()),
            pinned: false,
        });
    }
    v
}

/// Numeric comparison of dotted versions ("1.10" > "1.9"); non-digits separate parts.
pub fn newer(latest: &str, installed: &str) -> bool {
    let parts = |s: &str| -> Vec<u64> {
        s.split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let (a, b) = (parts(latest), parts(installed));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return x > y;
        }
    }
    false
}

/// Value of a Sparkle field in one appcast item, as an attribute (`sparkle:x="1.2"`) or an
/// element (`<sparkle:x>1.2</sparkle:x>`).
fn field(item: &str, name: &str) -> Option<String> {
    let attr = format!("sparkle:{}=\"", name);
    if let Some(i) = item.find(&attr) {
        let rest = &item[i + attr.len()..];
        return rest.split('"').next().map(|s| s.trim().to_string());
    }
    let open = format!("<sparkle:{}>", name);
    let i = item.find(&open)?;
    let rest = &item[i + open.len()..];
    rest.split('<').next().map(|s| s.trim().to_string())
}

/// Highest release version in a Sparkle appcast, skipping beta/other channels.
/// Returns (shortVersionString if any, else version).
pub fn parse_appcast(xml: &str) -> Option<String> {
    let mut best: Option<String> = None;
    for item in xml.split("<item").skip(1) {
        let item = item.split("</item>").next().unwrap_or(item);
        if item.contains("<sparkle:channel>") {
            continue;
        }
        let Some(v) = field(item, "shortVersionString").or_else(|| field(item, "version")) else {
            continue;
        };
        if v.is_empty() {
            continue;
        }
        if best.as_deref().is_none_or(|b| newer(&v, b)) {
            best = Some(v);
        }
    }
    best
}

// ------------------------------------------------------------------ collection

/// brew and mas: local, no network (brew is told not to auto-update).
fn local() -> (Vec<Update>, Vec<String>) {
    let mut v = Vec::new();
    let mut notes = Vec::new();
    match util::which("brew") {
        Some(brew) => {
            let brew = brew.to_string_lossy().into_owned();
            for (cask, flag) in [(false, "--formula"), (true, "--cask")] {
                let out = std::process::Command::new(&brew)
                    .args(["outdated", flag, "--verbose", "--greedy"])
                    .env("HOMEBREW_NO_AUTO_UPDATE", "1")
                    .current_dir(&crate::safety::ctx().home)
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .output();
                if let Ok(o) = out {
                    v.extend(parse_brew(&String::from_utf8_lossy(&o.stdout), cask));
                }
            }
            notes.push(
                "brew compares with its last `brew update` (Tasks > Homebrew refreshes it).".into(),
            );
        }
        None => notes.push("Homebrew not installed.".into()),
    }
    if util::which("mas").is_some() {
        v.extend(parse_mas(
            &util::output(&["mas", "outdated"]).unwrap_or_default(),
        ));
    } else {
        notes
            .push("App Store apps: install `mas` (brew install mas) to list their updates.".into());
    }
    (v, notes)
}

/// Apps that declare a Sparkle feed: (app path, name, installed version, feed URL).
pub fn sparkle_apps(ctx: &crate::safety::Ctx) -> Vec<(String, String, String, String)> {
    let mut v = Vec::new();
    for d in ["/Applications".to_string(), ctx.home_join("Applications")] {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.filter_map(Result::ok) {
            let p = e.path().to_string_lossy().into_owned();
            if !p.ends_with(".app") {
                continue;
            }
            let Ok(pl) = plist::Value::from_file(format!("{}/Contents/Info.plist", p)) else {
                continue;
            };
            let Some(d) = pl.as_dictionary() else {
                continue;
            };
            let s = |k: &str| d.get(k).and_then(|x| x.as_string()).map(String::from);
            let Some(feed) = s("SUFeedURL").filter(|u| u.starts_with("https://")) else {
                continue;
            };
            let ver = s("CFBundleShortVersionString")
                .or_else(|| s("CFBundleVersion"))
                .unwrap_or_default();
            let name = Path::new(&p)
                .file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            v.push((p, name, ver, feed));
        }
    }
    v.sort_by_cached_key(|a| a.1.to_lowercase());
    v
}

/// Host part of an https URL, for the confirm dialog.
pub fn host(url: &str) -> &str {
    url.trim_start_matches("https://")
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(url)
}

pub fn check_local(state: Arc<Mutex<State>>, busy: Arc<AtomicBool>) {
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let _done = util::ClearOnDrop(busy);
        let (v, notes) = local();
        let mut s = state.lock().unwrap();
        s.items.retain(|u| matches!(u.source, Source::Sparkle(_)));
        s.items.extend(v);
        s.notes = notes;
        s.local_done = true;
    });
}

/// Fetch each feed (https only, 10 s each, several at once) and keep newer versions.
pub fn check_sparkle(state: Arc<Mutex<State>>, apps: Vec<(String, String, String, String)>) {
    {
        let mut s = state.lock().unwrap();
        if s.sparkle_running {
            return;
        }
        s.sparkle_running = true;
    }
    std::thread::spawn(move || {
        use rayon::prelude::*;
        let found: Vec<Update> = apps
            .par_iter()
            .filter_map(|(path, name, ver, feed)| {
                let xml = util::output(&[
                    "/usr/bin/curl",
                    "-fsSL",
                    "--proto",
                    "=https",
                    "--max-time",
                    "10",
                    "--max-filesize",
                    "5000000",
                    feed,
                ])?;
                let latest = parse_appcast(&xml)?;
                newer(&latest, ver).then(|| Update {
                    name: name.clone(),
                    installed: ver.clone(),
                    latest,
                    source: Source::Sparkle(path.clone()),
                    pinned: false,
                })
            })
            .collect();
        let mut s = state.lock().unwrap();
        s.items.retain(|u| !matches!(u.source, Source::Sparkle(_)));
        s.items.extend(found);
        s.sparkle_done = true;
        s.sparkle_running = false;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brew_lines() {
        let f = "node (20.1.0) < 21.0.0\npython@3.12 (3.12.1, 3.12.2) < 3.12.3\nfoo (1.0) < 1.1 [pinned at 1.0]\nWarning: something\n";
        let v = parse_brew(f, false);
        assert_eq!(v.len(), 3);
        assert_eq!(
            (
                v[0].name.as_str(),
                v[0].installed.as_str(),
                v[0].latest.as_str()
            ),
            ("node", "20.1.0", "21.0.0")
        );
        assert_eq!(v[1].installed, "3.12.2"); // newest installed
        assert!(v[2].pinned && v[2].cmd().is_none());
        assert_eq!(v[0].cmd().unwrap().argv, ["brew", "upgrade", "node"]);
        let c = parse_brew("google-chrome (131.0.1) != 132.0.2\n", true);
        assert_eq!(c[0].source, Source::Cask);
        assert_eq!(
            c[0].cmd().unwrap().argv,
            ["brew", "upgrade", "--cask", "google-chrome"]
        );
    }

    #[test]
    fn mas_lines() {
        let v = parse_mas(
            "497799835 Xcode (15.0 -> 15.1)\n1295203466 Microsoft Remote Desktop (10.9.1 -> 10.9.2)\nnope\n",
        );
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].name, "Microsoft Remote Desktop");
        assert_eq!(v[1].source, Source::Mas("1295203466".into()));
        assert_eq!(v[0].cmd().unwrap().argv, ["mas", "upgrade", "497799835"]);
    }

    #[test]
    fn versions_and_appcast() {
        assert!(newer("1.10", "1.9"));
        assert!(newer("2.0.1", "2.0"));
        assert!(!newer("2.0", "2.0.0"));
        assert!(!newer("1.2 (45)", "1.2 (45)"));
        let feed = r#"<rss><channel>
<item><title>3.2</title><enclosure url="https://x/a.zip" sparkle:version="320" sparkle:shortVersionString="3.2"/></item>
<item><title>3.10</title><sparkle:version>3100</sparkle:version><sparkle:shortVersionString>3.10</sparkle:shortVersionString></item>
<item><title>4.0 beta</title><sparkle:channel>beta</sparkle:channel><sparkle:shortVersionString>4.0</sparkle:shortVersionString></item>
</channel></rss>"#;
        assert_eq!(parse_appcast(feed).as_deref(), Some("3.10"));
        assert_eq!(parse_appcast("<rss></rss>"), None);
        assert_eq!(host("https://example.com/appcast.xml?x=1"), "example.com");
    }
}
