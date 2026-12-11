//! App extensions (`pluginkit`) and system extensions (`systemextensionsctl`).
//!
//! App extensions of the user can be turned off and on again with `pluginkit -e ignore|use`
//! (reversible, no sudo). Apple's and company-managed ones are refused. System extensions
//! (network filters, endpoint security, drivers) are listed only: most belong to security
//! software, and changing them needs the app that installed them.

use crate::managed;
use crate::startup::{DRow, Tone};
use crate::util::{self, Cmd};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtItem {
    pub id: String,
    pub version: String,
    /// pluginkit election: '+' use, '-' ignore, ' ' default, others ('!' '=' '?') as printed
    pub mark: char,
    pub name: String,
    pub path: String,
    pub sdk: String,
    pub parent: String,
    /// System extension (systemextensionsctl): read-only, `state` as printed.
    pub system: bool,
    pub state: String,
    pub managed: bool,
    pub fields: Vec<(String, String)>,
}

impl ExtItem {
    pub fn apple(&self) -> bool {
        self.id.starts_with("com.apple.") || self.path.starts_with("/System/")
    }

    pub fn enabled(&self) -> bool {
        if self.system {
            self.state.contains("enabled")
        } else {
            self.mark != '-'
        }
    }

    pub fn status(&self) -> &'static str {
        if self.enabled() { "on" } else { "off" }
    }

    /// Short kind for the list, from the extension point.
    pub fn kind(&self) -> String {
        if self.system {
            return "system".into();
        }
        let s = self.sdk.as_str();
        let k = match s {
            _ if s.contains("Safari") || s.contains("safari") => "Safari",
            _ if s.contains("quicklook.preview") => "Quick Look",
            _ if s.contains("quicklook.thumbnail") => "Thumbnail",
            _ if s.contains("share-services") => "Share",
            _ if s.contains("widgetkit") => "Widget",
            _ if s.contains("FinderSync") => "Finder",
            _ if s.contains("spotlight") => "Spotlight",
            _ if s.contains("fileprovider") => "Files",
            _ if s.contains("usernotifications") => "Notification",
            _ if s.contains("appintents") || s.contains("intents") => "Intents",
            _ if s.contains("photo-editing") => "Photos",
            _ if s.contains("screensaver") => "Screen saver",
            _ if s.contains("textinputmethod") => "Input",
            _ => s.rsplit('.').next().unwrap_or(s),
        };
        k.to_string()
    }

    /// Why this one can't be toggled here (None = it can).
    pub fn refusal(&self) -> Option<&'static str> {
        if self.managed {
            Some("Company-managed / security software - not changeable here.")
        } else if self.system {
            Some(
                "System extension: change it in the app that installed it, or System Settings > General > Login Items & Extensions.",
            )
        } else if self.apple() {
            Some("Part of macOS - not changeable here.")
        } else {
            None
        }
    }

    /// `pluginkit -e ignore|use -i <id>`: turns it off / back on for this user.
    pub fn toggle_cmd(&self) -> Cmd {
        let (label, verb) = if self.enabled() {
            ("Turn the extension off", "ignore")
        } else {
            ("Turn the extension on", "use")
        };
        Cmd::new(label, &["pluginkit", "-e", verb, "-i", &self.id], false)
    }

    pub fn details(&self) -> Vec<DRow> {
        let mut rows = vec![DRow::Heading(if self.system {
            "System extension".into()
        } else {
            "App extension (pluginkit)".into()
        })];
        let mut kv = |k: &str, v: &str, tone| {
            if !v.is_empty() {
                rows.push(DRow::Kv {
                    indent: 1,
                    key: k.into(),
                    val: v.into(),
                    tone,
                });
            }
        };
        kv("Identifier", &self.id, Tone::Accent);
        kv("Version", &self.version, Tone::Normal);
        kv(
            "Status",
            if self.system {
                &self.state
            } else {
                self.status()
            },
            if self.enabled() {
                Tone::Ok
            } else {
                Tone::Muted
            },
        );
        for (k, v) in &self.fields {
            kv(k, v, Tone::Normal);
        }
        rows.push(DRow::Blank);
        rows.push(DRow::Text {
            indent: 1,
            text: self
                .refusal()
                .unwrap_or("Space turns it off / on again (pluginkit -e ignore|use).")
                .into(),
            tone: Tone::Normal,
        });
        rows
    }
}

/// `pluginkit -mAvvv`: a header line `<mark>    <id>(<version>)`, then tab-indented
/// `key = value` lines.
pub fn parse_pluginkit(out: &str) -> Vec<ExtItem> {
    let mut v: Vec<ExtItem> = Vec::new();
    for line in out.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with('\t') {
            let Some(it) = v.last_mut() else { continue };
            let Some((k, val)) = line.trim().split_once(" = ") else {
                continue;
            };
            let (k, val) = (k.trim(), val.trim());
            match k {
                "Path" => it.path = val.into(),
                "SDK" => it.sdk = val.into(),
                "Display Name" => it.name = val.into(),
                "Parent Name" => it.parent = val.into(),
                "UUID" | "Timestamp" | "Platform" | "Short Name" => continue,
                _ => {}
            }
            it.fields.push((k.into(), val.into()));
            continue;
        }
        let mark = line.chars().next().unwrap_or(' ');
        let rest = line[mark.len_utf8()..].trim();
        let (id, ver) = match rest.find('(') {
            Some(i) if rest.ends_with(')') => (&rest[..i], &rest[i + 1..rest.len() - 1]),
            _ => (rest, ""),
        };
        if id.is_empty() || id.contains(' ') {
            continue;
        }
        v.push(ExtItem {
            id: id.into(),
            version: if ver == "(null)" {
                String::new()
            } else {
                ver.into()
            },
            mark,
            ..Default::default()
        });
    }
    for it in &mut v {
        if it.name.is_empty() {
            it.name = it.id.clone();
        }
        it.managed = managed::is_managed_id(&it.id) || managed::is_managed_path(&it.path);
    }
    v
}

/// `systemextensionsctl list`: tab-separated rows
/// `enabled  active  teamID  bundleID (version)  name  [state]`.
pub fn parse_sysext(out: &str) -> Vec<ExtItem> {
    let mut v = Vec::new();
    for line in out.lines() {
        let f: Vec<&str> = line.split('\t').map(str::trim).collect();
        if f.len() < 6 || !f[3].contains('(') || f[3].starts_with("bundleID") {
            continue;
        }
        let (id, ver) = f[3]
            .split_once(" (")
            .map(|(a, b)| (a.trim(), b.trim_end_matches(')')))
            .unwrap_or((f[3], ""));
        let state = f[5].trim_matches(['[', ']']).to_string();
        let mut it = ExtItem {
            id: id.into(),
            version: ver.into(),
            mark: ' ',
            name: f[4].into(),
            system: true,
            state,
            fields: vec![
                ("Team".into(), f[2].into()),
                (
                    "Active".into(),
                    (if f[1] == "*" { "yes" } else { "no" }).into(),
                ),
            ],
            ..Default::default()
        };
        it.managed = managed::is_managed_id(&it.id) || managed::is_managed_name(&it.name);
        v.push(it);
    }
    v
}

/// All extensions: system ones first, then app extensions by parent app.
pub fn scan() -> Vec<ExtItem> {
    let mut v =
        parse_sysext(&util::output(&["/usr/bin/systemextensionsctl", "list"]).unwrap_or_default());
    let mut apps =
        parse_pluginkit(&util::output(&["/usr/bin/pluginkit", "-mAvvv"]).unwrap_or_default());
    apps.sort_by_cached_key(|i| (i.parent.to_lowercase(), i.name.to_lowercase()));
    v.extend(apps);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const PK: &str = "     com.apple.calculator.CalculatorWidget(11.0)
\t            Path = /System/Applications/Calculator.app/Contents/PlugIns/CalculatorWidget.appex
\t             SDK = com.apple.widgetkit-extension
\t    Display Name = CalculatorWidget
\t     Parent Name = Calculator

-    jp.example.chat.ShareExt(26.6.0)
\t            Path = /Applications/Chat.app/Contents/PlugIns/ShareExt.appex
\t            UUID = 1BBA3E80
\t             SDK = com.apple.share-services
\t    Display Name = Share to Chat
\t     Parent Name = Chat

+    md.example.quicklook(1.15.1)
\t            Path = /Applications/Notes2.app/Contents/PlugIns/QL.appex
\t             SDK = com.apple.quicklook.preview
\t     Parent Name = Notes2

     com.zscaler.ext((null))
\t            Path = /Applications/Zscaler/Zscaler.app/Contents/PlugIns/x.appex
";

    #[test]
    fn parses_pluginkit() {
        let v = parse_pluginkit(PK);
        assert_eq!(v.len(), 4);
        let calc = &v[0];
        assert!(calc.apple() && calc.refusal().is_some());
        assert_eq!(calc.kind(), "Widget");
        let share = &v[1];
        assert_eq!(share.mark, '-');
        assert!(!share.enabled());
        assert_eq!(share.name, "Share to Chat");
        assert_eq!(share.parent, "Chat");
        assert_eq!(share.kind(), "Share");
        assert!(share.refusal().is_none());
        // off -> `use` turns it back on
        assert_eq!(
            share.toggle_cmd().argv,
            ["pluginkit", "-e", "use", "-i", "jp.example.chat.ShareExt"]
        );
        let ql = &v[2];
        assert!(ql.enabled());
        assert_eq!(ql.name, "md.example.quicklook"); // no Display Name
        assert_eq!(ql.kind(), "Quick Look");
        assert_eq!(ql.toggle_cmd().argv[2], "ignore");
        let z = &v[3];
        assert_eq!(z.version, "");
        assert!(z.managed && z.refusal().is_some());
    }

    #[test]
    fn parses_system_extensions() {
        let out = "2 extension(s)
--- com.apple.system_extension.network_extension
enabled\tactive\tteamID\tbundleID (version)\tname\t[state]
*\t*\tPXPZ95SK77\tcom.paloaltonetworks.GlobalProtect.client.extension (6.2.1/1)\tGlobalProtectExtension\t[activated enabled]
\t\tABCDE12345\tcom.example.filter (1.0/1)\tExample Filter\t[activated waiting for user]
";
        let v = parse_sysext(out);
        assert_eq!(v.len(), 2);
        assert!(v[0].system && v[0].enabled());
        assert_eq!(
            v[0].id,
            "com.paloaltonetworks.GlobalProtect.client.extension"
        );
        assert_eq!(v[0].version, "6.2.1/1");
        assert!(v[0].refusal().is_some());
        assert!(!v[1].enabled());
        assert_eq!(v[1].state, "activated waiting for user");
        assert!(parse_sysext("0 extension(s)\n").is_empty());
    }
}
