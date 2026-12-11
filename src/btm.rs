//! Login items and background tasks from Background Task Management (`sfltool dumpbtm`).
//!
//! Read-only: macOS has no supported command to turn these on or off, so the view points to
//! System Settings > General > Login Items (legacy launchd agents can also be toggled in the
//! Launch agents view). The output format is undocumented: parsing is lenient and anything
//! unrecognised is skipped rather than guessed.

use std::collections::HashMap;

use crate::managed;
use crate::startup::{DRow, Tone};
use crate::util;

pub const SETTINGS_URL: &str = "x-apple.systempreferences:com.apple.LoginItems-Settings.extension";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BtmItem {
    pub name: String,
    pub developer: String,
    pub team: String,
    /// "login item", "agent", "legacy agent", "background tasks"...
    pub kind: String,
    pub enabled: bool,
    pub allowed: bool,
    pub identifier: String,
    pub url: String,
    pub exe: String,
    pub bundle_id: String,
    pub parent: String,
    /// Name of the app / developer entry `parent` points to.
    pub parent_name: String,
    pub managed: bool,
    /// key/value pairs as printed, for the details view
    pub fields: Vec<(String, String)>,
}

/// Types that run something at login or in the background. App and developer entries are
/// only owners of those; Quick Look, Spotlight and dock tiles belong in Extensions.
const RUNS: &[&str] = &[
    "login item",
    "agent",
    "daemon",
    "legacy agent",
    "legacy daemon",
    "background tasks",
];

impl BtmItem {
    pub fn runs(&self) -> bool {
        RUNS.contains(&self.kind.as_str())
    }

    pub fn status(&self) -> &'static str {
        match (self.enabled, self.allowed) {
            (true, true) => "on",
            (true, false) => "blocked",
            _ => "off",
        }
    }

    pub fn legacy(&self) -> bool {
        self.kind.starts_with("legacy")
    }

    /// The app or vendor shown in the FROM column.
    pub fn from(&self) -> &str {
        if !self.parent_name.is_empty() {
            &self.parent_name
        } else if !self.developer.is_empty() {
            &self.developer
        } else {
            &self.team
        }
    }

    /// Executable, else the item's URL (plist or bundle).
    pub fn path(&self) -> &str {
        if !self.exe.is_empty() {
            &self.exe
        } else {
            &self.url
        }
    }

    pub fn details(&self) -> Vec<DRow> {
        let mut rows = vec![DRow::Heading("Background Task Management".into())];
        for (k, v) in &self.fields {
            let tone = match k.as_str() {
                "Name" => Tone::Accent,
                "Disposition" if self.enabled => Tone::Ok,
                "Disposition" => Tone::Muted,
                _ => Tone::Normal,
            };
            rows.push(DRow::Kv {
                indent: 1,
                key: k.clone(),
                val: v.clone(),
                tone,
            });
        }
        rows.push(DRow::Blank);
        rows.push(DRow::Heading("Change it".into()));
        let how = if self.managed {
            "Company-managed / security software: leave it alone."
        } else if self.legacy() {
            "Legacy launchd agent: toggle it in the Launch agents view ([), or in System Settings (o)."
        } else {
            "System Settings > General > Login Items & Extensions (press o)."
        };
        rows.push(DRow::Text {
            indent: 1,
            text: how.into(),
            tone: Tone::Normal,
        });
        rows
    }
}

/// `(null)` and empty values -> "".
fn val(v: &str) -> String {
    let v = v.trim();
    if v == "(null)" {
        String::new()
    } else {
        v.to_string()
    }
}

/// `app (0x2)` -> `app`
fn kind(v: &str) -> String {
    v.split(" (0x").next().unwrap_or(v).trim().to_string()
}

/// Items of the `Records for UID <uid>` section, all types (parents resolved).
pub fn parse(out: &str, uid: u32) -> Vec<BtmItem> {
    let mut items = Vec::new();
    let mut in_uid = false;
    let mut cur: Option<BtmItem> = None;
    let flush = |cur: &mut Option<BtmItem>, items: &mut Vec<BtmItem>| {
        if let Some(it) = cur.take()
            && !it.identifier.is_empty()
        {
            items.push(it);
        }
    };
    for line in out.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Records for UID ") {
            flush(&mut cur, &mut items);
            in_uid = rest
                .split(':')
                .next()
                .and_then(|u| u.trim().parse::<i64>().ok())
                == Some(uid as i64);
            continue;
        }
        if !in_uid {
            continue;
        }
        if t.starts_with('#') && t.ends_with(':') {
            flush(&mut cur, &mut items);
            cur = Some(BtmItem::default());
            continue;
        }
        let (Some(it), Some((k, v))) = (cur.as_mut(), t.split_once(": ")) else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        it.fields.push((k.to_string(), v.to_string()));
        match k {
            "Name" => it.name = val(v),
            "Developer Name" => it.developer = val(v),
            "Team Identifier" => it.team = val(v),
            "Type" => it.kind = kind(v),
            "Disposition" => {
                let flags: Vec<&str> = v
                    .trim_start_matches('[')
                    .split(']')
                    .next()
                    .unwrap_or("")
                    .split(',')
                    .map(str::trim)
                    .collect();
                it.enabled = flags.contains(&"enabled");
                it.allowed = flags.contains(&"allowed");
            }
            "Identifier" => it.identifier = val(v),
            "URL" => it.url = val(v),
            "Executable Path" => it.exe = val(v),
            "Bundle Identifier" => it.bundle_id = val(v),
            "Parent Identifier" => it.parent = val(v),
            _ => {}
        }
    }
    flush(&mut cur, &mut items);
    let names: HashMap<String, String> = items
        .iter()
        .map(|i| (i.identifier.clone(), i.name.clone()))
        .collect();
    for it in &mut items {
        if let Some(n) = names.get(&it.parent) {
            it.parent_name = n.clone();
        }
        it.managed = managed::is_managed_name(&it.name)
            || managed::is_managed_name(&it.developer)
            || managed::is_managed_id(&it.bundle_id)
            || managed::is_managed_path(&it.url)
            || managed::is_managed_path(&it.exe)
            || it
                .identifier
                .split_once('.')
                .is_some_and(|(_, id)| managed::is_managed_id(id));
    }
    items
}

/// Login items and background tasks of the current user. Err when sfltool is missing or
/// prints nothing usable (format changed, or it needs privileges on this macOS).
pub fn scan(uid: u32) -> Result<Vec<BtmItem>, String> {
    let (ok, out) = util::output_all(&["/usr/bin/sfltool".into(), "dumpbtm".into()]);
    let all = parse(&out, uid);
    if all.is_empty() {
        let why = out
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no output");
        return Err(if ok {
            "sfltool dumpbtm listed nothing for this user.".into()
        } else {
            format!("sfltool dumpbtm failed: {}", util::oneline(why.trim()))
        });
    }
    let mut v: Vec<BtmItem> = all.into_iter().filter(|i| i.runs()).collect();
    // sfltool writes the home folder as /Users/<uid>/
    let uhome = format!("/Users/{}/", uid);
    for it in &mut v {
        for p in [&mut it.url, &mut it.exe] {
            if let Some(rest) = p.strip_prefix(&uhome) {
                *p = format!("~/{}", rest);
            }
        }
    }
    v.sort_by_cached_key(|i| (i.from().to_lowercase(), i.name.to_lowercase()));
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
========================
 Records for UID 0 : FFFFEEEE-DDDD-CCCC-BBBB-AAAA00000000
========================
 Items:

 #1:
                 UUID: 1
                 Name: RootThing
                 Type: daemon (0x10)
          Disposition: [enabled, allowed, notified] (0xb)
           Identifier: 16.com.root.thing

========================
 Records for UID 501 : C820B186-2E56-4EA8-B9A4-99CDA8E838CC
========================

 ServiceManagement migrated: true

 Items:

 #1:
                 UUID: 65202104
                 Name: Foo
       Developer Name: Foo Inc
      Team Identifier: ABCDE12345
                 Type: app (0x2)
                Flags: [  ] (0)
          Disposition: [disabled, allowed, notified] (0xa)
           Identifier: 2.com.foo.app
                  URL: /Applications/Foo.app
    Bundle Identifier: com.foo.app

 #2:
                 UUID: CA6B5C0C
                 Name: Foo helper
       Developer Name: (null)
                 Type: agent (0x8)
          Disposition: [enabled, allowed, notified] (0xb)
           Identifier: 8.com.foo.helper
                  URL: Contents/Library/LaunchAgents/com.foo.helper.plist
      Executable Path: Contents/MacOS/helper
    Parent Identifier: 2.com.foo.app

 #3:
                 UUID: 7B857863
                 Name: Updater
       Developer Name: Bar LLC
                 Type: legacy agent (0x10008)
                Flags: [ legacy ] (0x1)
          Disposition: [disabled, allowed, not notified] (0x2)
           Identifier: 8.com.bar.updater
                  URL: /Users/501/Library/LaunchAgents/com.bar.updater.plist
      Executable Path: /Users/501/Library/Application Support/Bar/updater
    Parent Identifier: Bar

 #4:
                 UUID: 790A3AF7
                 Name: Zscaler
                 Type: login item (0x4)
          Disposition: [enabled, allowed, notified] (0xb)
           Identifier: 4.com.zscaler.Zscaler
                  URL: /Applications/Zscaler/Zscaler.app

 #5:
                 UUID: B514B54A
                 Name: thumbs.appex
                 Type: quicklook (0x800)
          Disposition: [enabled, allowed, notified] (0xb)
           Identifier: 2048.com.foo.thumbs
";

    #[test]
    fn parses_current_user_only() {
        let all = parse(SAMPLE, 501);
        assert_eq!(all.len(), 5);
        assert!(!all.iter().any(|i| i.name == "RootThing"));
        let helper = all.iter().find(|i| i.name == "Foo helper").unwrap();
        assert_eq!(helper.kind, "agent");
        assert!(helper.enabled && helper.allowed);
        assert_eq!(helper.status(), "on");
        assert_eq!(helper.from(), "Foo");
        assert_eq!(helper.developer, ""); // (null)
        assert_eq!(helper.path(), "Contents/MacOS/helper");
        let up = all.iter().find(|i| i.name == "Updater").unwrap();
        assert!(up.legacy());
        assert_eq!(up.status(), "off");
        assert_eq!(up.from(), "Bar LLC"); // parent "Bar" is not an entry here
        let z = all.iter().find(|i| i.name == "Zscaler").unwrap();
        assert!(z.managed);
        assert!(!helper.managed);
        let runs: Vec<&str> = all
            .iter()
            .filter(|i| i.runs())
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(runs, ["Foo helper", "Updater", "Zscaler"]);
    }

    #[test]
    fn unknown_text_gives_nothing() {
        assert!(parse("something else entirely\n", 501).is_empty());
        assert!(parse(SAMPLE, 777).is_empty());
    }
}
