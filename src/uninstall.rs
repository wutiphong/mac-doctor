//! App uninstaller: an app's leftovers in ~/Library (found by bundle id, or by app name as a
//! weaker match), and leftovers of apps that are no longer installed ("orphans").
//!
//! Everything found here goes through the normal cleaner `Plan` (Trash only, `can_trash`,
//! managed checks). Places this tool must not trash (Preferences, LaunchAgents that need a
//! bootout first, system folders) come back as `Mode::Manual` items with what to do instead.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::cleaner::{Item, Level, Mode};
use crate::managed;
use crate::safety::{self, Ctx};
use crate::util;

/// ~/Library folders whose entries are named after a bundle id (`<id>`, `<id>.<suffix>`,
/// `<id>.savedState`, `<id>.binarycookies`...).
const ID_DIRS: &[&str] = &[
    "Containers",
    "Application Scripts",
    "Application Support",
    "Caches",
    "HTTPStorages",
    "WebKit",
    "Logs",
    "Saved Application State",
    "Cookies",
];

/// ~/Library folders where an app's own folder is often just its name.
const NAME_DIRS: &[&str] = &["Application Support", "Caches", "Logs"];

/// System-wide places: shown, never trashed from here (they need an admin password).
const SYSTEM_DIRS: &[&str] = &[
    "/Library/LaunchDaemons",
    "/Library/LaunchAgents",
    "/Library/PrivilegedHelperTools",
    "/Library/Application Support",
];

/// Apple's own ids, including older ones (Shortcuts was Workflow): never orphans.
const APPLE_PREFIXES: &[&str] = &["com.apple.", "is.workflow.", "developer.apple."];

/// Suffixes stripped from an entry name before comparing it with a bundle id.
const SUFFIXES: &[&str] = &[".savedState", ".binarycookies", ".plist"];

fn core(name: &str) -> &str {
    SUFFIXES
        .iter()
        .find_map(|s| name.strip_suffix(s))
        .unwrap_or(name)
}

/// `id` itself, or an id nested under it (`com.foo.app.helper` under `com.foo.app`).
/// Bundle ids are case-insensitive (`net.metaquotes.wine.MetaTrader5` writes
/// `net.metaquotes.wine.metatrader5`), so every comparison ignores ASCII case.
fn under(name: &str, id: &str) -> bool {
    let (n, i) = (name.as_bytes(), id.as_bytes());
    n.len() >= i.len()
        && n[..i.len()].eq_ignore_ascii_case(i)
        && (n.len() == i.len() || n[i.len()] == b'.')
}

/// The installed bundle id that owns `name`: the longest one that `name` is, or is nested
/// under. `com.google.Chrome.canary` belongs to Canary when that is installed, not Chrome.
fn owner<'a>(name: &str, installed: &'a HashSet<String>) -> Option<&'a str> {
    installed
        .iter()
        .filter(|id| under(name, id))
        .max_by_key(|id| id.len())
        .map(|s| s.as_str())
}

/// The bundle id inside an app-group / team-prefixed name: `group.com.foo`,
/// `ABCDE12345.com.foo`, `ABCDE12345.group.com.foo`, `ABCDE12345.groups.com.foo` -> `com.foo`.
fn strip_group(name: &str) -> &str {
    let mut s = name;
    if let Some((team, rest)) = s.split_once('.')
        && team.len() == 10
        && team
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        s = rest;
    }
    for p in ["group.", "groups."] {
        if let Some(rest) = s.strip_prefix(p) {
            return rest;
        }
    }
    s
}

/// Looks like a reverse-DNS bundle id (`com.vendor.app`), not a plain folder name.
fn looks_like_id(s: &str) -> bool {
    s.matches('.').count() >= 2
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

pub struct AppInfo {
    pub path: String,
    pub name: String,
    pub id: Option<String>,
}

impl AppInfo {
    pub fn read(path: &str) -> AppInfo {
        let name = Path::new(path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        AppInfo {
            path: path.to_string(),
            name,
            id: managed::bundle_id(path),
        }
    }
}

/// Why an app bundle can't be trashed from here (None = it can).
pub fn app_refusal(ctx: &Ctx, app: &AppInfo, running: bool) -> Option<String> {
    if safety::is_symlink(&app.path) || app.path.starts_with("/System/") {
        return Some("part of macOS - cannot be removed".into());
    }
    if managed::is_managed_path(&app.path)
        || app.id.as_deref().is_some_and(managed::is_managed_id)
        || managed::is_managed_name(&app.name)
    {
        return Some("company-managed / security software - not touched".into());
    }
    if running {
        return Some("running - quit it first, then press r".into());
    }
    if !ctx.can_trash(&app.path) {
        return Some("protected location".into());
    }
    None
}

/// Executable paths of all running processes (`ps` comm is the full path for apps).
pub fn running_paths() -> Vec<String> {
    util::output(&["/bin/ps", "-axo", "comm="])
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .collect()
}

pub fn is_running(app: &str, procs: &[String]) -> bool {
    let pre = format!("{}/", app.trim_end_matches('/'));
    procs.iter().any(|p| p.starts_with(&pre))
}

fn item(ctx: &Ctx, path: &str, level: Level, why: &str) -> Item {
    let mode = if fs::symlink_metadata(path)
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        Mode::Dir
    } else {
        Mode::File
    };
    let it = Item::new(ctx.tilde(path), path, level, mode).extra(why);
    if managed::is_managed_path(path) {
        it.set_level(Level::Careful);
    }
    it
}

fn manual(ctx: &Ctx, path: &str, why: &str, todo: &str) -> Item {
    let mut it = Item::new(ctx.tilde(path), path, Level::Review, Mode::Manual)
        .extra(why)
        .note(todo);
    it.cmd = Some(todo.to_string());
    it
}

fn entries(dir: &str) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return vec![];
    };
    let mut v: Vec<String> = rd
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// launchd plist: Label and the program it runs.
fn launchd_info(path: &str) -> (Option<String>, Option<String>) {
    let Ok(v) = plist::Value::from_file(path) else {
        return (None, None);
    };
    let Some(d) = v.as_dictionary() else {
        return (None, None);
    };
    let label = d.get("Label").and_then(|l| l.as_string()).map(String::from);
    let prog = d
        .get("Program")
        .and_then(|p| p.as_string())
        .or_else(|| {
            d.get("ProgramArguments")
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
                .and_then(|p| p.as_string())
        })
        .map(String::from);
    (label, prog)
}

/// The app bundle (first) and everything that belongs to it.
pub fn find(ctx: &Ctx, app: &AppInfo, installed: &HashSet<String>, procs: &[String]) -> Vec<Item> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let running = is_running(&app.path, procs);
    let a = Item::new(
        format!("{}.app", app.name),
        &app.path,
        Level::Safe,
        Mode::Dir,
    )
    .extra("the app")
    .note("The application itself.");
    if let Some(why) = app_refusal(ctx, app, running) {
        a.set_level(Level::Careful);
        a.set_extra(why);
    }
    seen.insert(app.path.clone());
    out.push(a);

    let id = app.id.as_deref().filter(|i| !i.is_empty());
    let mine = |n: &str| {
        id.is_some_and(|id| owner(core(n), installed).unwrap_or(id) == id && under(core(n), id))
    };
    let lib = |rel: &str| ctx.lib(rel);
    let mut add = |out: &mut Vec<Item>, it: Item| {
        if seen.insert(it.path.clone()) {
            out.push(it);
        }
    };

    for d in ID_DIRS {
        let dir = lib(d);
        for n in entries(&dir) {
            if mine(&n) {
                add(
                    &mut out,
                    item(ctx, &format!("{}/{}", dir, n), Level::Safe, "bundle id"),
                );
            }
        }
    }
    // shared app-group containers: `group.<id>`, `<TEAM>.<id>`, `<TEAM>.group.<id>`
    if let Some(id) = id {
        let dir = lib("Group Containers");
        for n in entries(&dir) {
            let (l, id_l) = (n.to_ascii_lowercase(), id.to_ascii_lowercase());
            if l == format!("group.{}", id_l) || l.ends_with(&format!(".{}", id_l)) {
                add(
                    &mut out,
                    item(
                        ctx,
                        &format!("{}/{}", dir, n),
                        Level::Review,
                        "app group (may be shared)",
                    ),
                );
            }
        }
    }
    // folders named after the app: weaker, never pre-selected
    if app.name.chars().count() >= 3 {
        for d in NAME_DIRS {
            let p = format!("{}/{}", lib(d), app.name);
            if safety::lexists(&p) {
                add(&mut out, item(ctx, &p, Level::Review, "app name"));
            }
        }
    }
    if let Some(id) = id {
        // Preferences are a protected tree here (cfprefsd caches them anyway)
        for sub in ["Preferences", "Preferences/ByHost"] {
            let dir = lib(sub);
            for n in entries(&dir) {
                if n.ends_with(".plist") && mine(&n) {
                    add(
                        &mut out,
                        manual(
                            ctx,
                            &format!("{}/{}", dir, n),
                            "preferences",
                            &format!("quit the app, then: defaults delete {}", id),
                        ),
                    );
                }
            }
        }
    }
    // login agents: need a bootout before the plist goes
    let la = lib("LaunchAgents");
    for n in entries(&la) {
        let p = format!("{}/{}", la, n);
        let (label, prog) = launchd_info(&p);
        let by_id = id.is_some_and(|id| label.as_deref().is_some_and(|l| under(l, id)));
        let by_prog = prog.is_some_and(|pr| pr.starts_with(&format!("{}/", app.path)));
        if by_id || by_prog {
            add(
                &mut out,
                manual(
                    ctx,
                    &p,
                    "login agent",
                    "remove it in the Startup tab (4): it is stopped first",
                ),
            );
        }
    }
    if let Some(id) = id {
        for dir in SYSTEM_DIRS {
            for n in entries(dir) {
                let p = format!("{}/{}", dir, n);
                let hit = under(core(&n), id)
                    || (*dir != "/Library/Application Support"
                        && launchd_info(&p).0.is_some_and(|l| under(&l, id)));
                if hit {
                    add(
                        &mut out,
                        manual(
                            ctx,
                            &p,
                            "system-wide",
                            "needs an admin password: move it to the Trash in Finder",
                        ),
                    );
                }
            }
        }
    }
    out
}

/// Bundle ids of every installed app (Spotlight + the usual folders) and of every launchd
/// job, so a helper of something still installed is not called an orphan.
pub fn installed_ids(ctx: &Ctx) -> HashSet<String> {
    let mut apps: Vec<String> = util::output(&[
        "/usr/bin/mdfind",
        "kMDItemContentType == 'com.apple.application-bundle'",
    ])
    .unwrap_or_default()
    .lines()
    .map(String::from)
    .collect();
    for d in [
        "/Applications".to_string(),
        "/Applications/Utilities".into(),
        "/System/Applications".into(),
        "/System/Applications/Utilities".into(),
        ctx.home_join("Applications"),
    ] {
        for n in entries(&d) {
            if n.ends_with(".app") {
                apps.push(format!("{}/{}", d, n));
            } else if let Ok(sub) = fs::read_dir(format!("{}/{}", d, n)) {
                // one level of vendor folders (/Applications/Vendor/App.app)
                for e in sub.filter_map(Result::ok) {
                    let p = e.path().to_string_lossy().into_owned();
                    if p.ends_with(".app") {
                        apps.push(p);
                    }
                }
            }
        }
    }
    let mut ids: HashSet<String> = apps.iter().filter_map(|a| managed::bundle_id(a)).collect();
    // bundles inside apps (extensions, XPC services, login items, helpers) have ids of
    // their own that need not share the app's prefix (`LINE.VideoPreviewService` in LINE)
    for a in &apps {
        for sub in [
            "PlugIns",
            "XPCServices",
            "Library/LoginItems",
            "Library/LaunchServices",
            "Helpers",
        ] {
            let dir = format!("{}/Contents/{}", a, sub);
            for n in entries(&dir) {
                if let Some(id) = managed::bundle_id(&format!("{}/{}", dir, n)) {
                    ids.insert(id);
                }
            }
        }
    }
    // every extension the system has registered: `+    com.foo.ext(1.0)`
    for l in util::output(&["/usr/bin/pluginkit", "-mA"])
        .unwrap_or_default()
        .lines()
    {
        let l = l.trim_start_matches(['+', '-', '!', '=', '?', ' ']);
        if let Some(id) = l.split('(').next().map(str::trim)
            && !id.is_empty()
        {
            ids.insert(id.to_string());
        }
    }
    for d in [
        ctx.lib("LaunchAgents"),
        "/Library/LaunchAgents".into(),
        "/Library/LaunchDaemons".into(),
    ] {
        for n in entries(&d) {
            if let (Some(l), _) = launchd_info(&format!("{}/{}", d, n)) {
                ids.insert(l);
            }
        }
    }
    ids
}

/// Leftovers named after a bundle id that no installed app or launchd job owns. All REVIEW:
/// command-line tools and helpers without an app bundle land here too.
pub fn orphans(ctx: &Ctx, installed: &HashSet<String>) -> Vec<Item> {
    let mut out = Vec::new();
    for d in ID_DIRS {
        let dir = ctx.lib(d);
        for n in entries(&dir) {
            let c = strip_group(core(&n));
            if !looks_like_id(c)
                || APPLE_PREFIXES
                    .iter()
                    .any(|p| c.to_ascii_lowercase().starts_with(p))
                || managed::is_managed_id(c)
                || owner(c, installed).is_some()
                // `com.vendor` folder of an installed `com.vendor.app`
                || installed.iter().any(|id| under(id, c))
            {
                continue;
            }
            let p = format!("{}/{}", dir, n);
            if managed::is_managed_path(&p) {
                continue;
            }
            out.push(item(ctx, &p, Level::Review, "no installed app"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn ids(v: &[&str]) -> HashSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn mkapp(dir: &Path, name: &str, id: &str) -> String {
        let app = dir.join(format!("{}.app", name));
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>{}</string></dict></plist>"#,
                id
            ),
        )
        .unwrap();
        app.to_string_lossy().into_owned()
    }

    fn touch(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "x").unwrap();
    }

    #[test]
    fn matching_rules() {
        assert!(under("com.foo.app", "com.foo.app"));
        assert!(under("com.foo.app.helper", "com.foo.app"));
        assert!(!under("com.foo.application", "com.foo.app"));
        assert!(under(
            "net.metaquotes.wine.metatrader5",
            "net.metaquotes.wine.MetaTrader5"
        ));
        assert!(!under(
            "net.metaquotes.wine.metatrader55",
            "net.metaquotes.wine.MetaTrader5"
        ));
        let inst = ids(&["com.google.Chrome", "com.google.Chrome.canary"]);
        assert_eq!(
            owner("com.google.Chrome.canary", &inst),
            Some("com.google.Chrome.canary")
        );
        assert_eq!(
            owner("com.google.Chrome.helper", &inst),
            Some("com.google.Chrome")
        );
        assert_eq!(core("com.foo.app.savedState"), "com.foo.app");
        assert!(looks_like_id("com.foo.app"));
        assert!(!looks_like_id("Google"));
        assert!(!looks_like_id("My Folder.v2.x y"));
        assert_eq!(strip_group("group.com.foo.app"), "com.foo.app");
        assert_eq!(strip_group("ABCDE12345.com.foo.app"), "com.foo.app");
        assert_eq!(
            strip_group("243LU875E5.groups.com.apple.podcasts"),
            "com.apple.podcasts"
        );
        assert_eq!(strip_group("com.foo.app"), "com.foo.app");
    }

    #[test]
    fn finds_leftovers_not_siblings() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        fs::create_dir_all(&home).unwrap(); // before Ctx: it resolves the real home path
        let ctx = Ctx::new(home.to_str().unwrap());
        // can_trash allows apps only in ~/ or /Applications
        let app = mkapp(&home.join("Applications"), "Foo", "com.foo.app");
        let lib = home.join("Library");
        for p in [
            "Containers/com.foo.app/Data/x",
            "Containers/com.foo.app.share-ext/x",
            "Application Support/Foo/x",
            "Application Support/com.foo.app/x",
            "Caches/com.foo.app/x",
            "Saved Application State/com.foo.app.savedState/x",
            "HTTPStorages/com.foo.app.binarycookies",
            "Group Containers/ABCDE12345.com.foo.app/x",
            "Logs/COM.FOO.APP/x",
            "Preferences/com.foo.app.plist",
            // not Foo's
            "Containers/com.foo.application/x",
            "Containers/com.foo.app.pro/x",
            "Caches/com.bar.app/x",
            "Application Support/Foobar/x",
        ] {
            touch(&lib.join(p));
        }
        let installed = ids(&["com.foo.app", "com.foo.app.pro"]);
        let found = find(&ctx, &AppInfo::read(&app), &installed, &[]);
        let paths: Vec<String> = found
            .iter()
            .map(|i| {
                i.path
                    .strip_prefix(lib.to_str().unwrap())
                    .unwrap_or(&i.path)
                    .to_string()
            })
            .collect();
        assert_eq!(found[0].path, app);
        assert_eq!(found[0].level(), Level::Safe, "{}", found[0].get_extra());
        for want in [
            "/Containers/com.foo.app",
            "/Containers/com.foo.app.share-ext",
            "/Application Support/Foo",
            "/Application Support/com.foo.app",
            "/Caches/com.foo.app",
            "/Saved Application State/com.foo.app.savedState",
            "/HTTPStorages/com.foo.app.binarycookies",
            "/Group Containers/ABCDE12345.com.foo.app",
            "/Preferences/com.foo.app.plist",
            "/Logs/COM.FOO.APP",
        ] {
            assert!(
                paths.iter().any(|p| p == want),
                "missing {} in {:?}",
                want,
                paths
            );
        }
        for not in [
            "com.foo.application",
            "com.foo.app.pro",
            "com.bar.app",
            "Foobar",
        ] {
            assert!(
                !paths.iter().any(|p| p.ends_with(not)),
                "{} wrongly matched",
                not
            );
        }
        let by = |suffix: &str| found.iter().find(|i| i.path.ends_with(suffix)).unwrap();
        assert_eq!(by("Containers/com.foo.app").level(), Level::Safe);
        assert_eq!(by("Application Support/Foo").level(), Level::Review);
        assert_eq!(by("ABCDE12345.com.foo.app").level(), Level::Review);
        // Preferences: protected tree -> manual, never trashed
        assert_eq!(by("com.foo.app.plist").mode, Mode::Manual);
    }

    #[test]
    fn refuses_running_symlinked_and_managed_apps() {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(d.path().join("h").to_str().unwrap());
        let app = mkapp(d.path(), "Foo", "com.foo.app");
        let exe = format!("{}/Contents/MacOS/Foo", app);
        let found = find(&ctx, &AppInfo::read(&app), &HashSet::new(), &[exe]);
        assert_eq!(found[0].level(), Level::Careful);
        let link = d.path().join("Link.app");
        symlink(&app, &link).unwrap();
        let info = AppInfo::read(link.to_str().unwrap());
        assert!(app_refusal(&ctx, &info, false).is_some());
        let z = mkapp(d.path(), "Zscaler", "com.zscaler.zscaler");
        assert!(app_refusal(&ctx, &AppInfo::read(&z), false).is_some());
    }

    #[test]
    fn orphans_skip_installed_apple_and_plain_names() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        let ctx = Ctx::new(home.to_str().unwrap());
        let lib = home.join("Library");
        for p in [
            "Containers/com.gone.app/x",
            "Saved Application State/com.gone.app.savedState/x",
            "Containers/com.kept.app.helper/x",
            "Application Support/com.kept/x",
            "Containers/com.apple.Notes/x",
            "Application Support/Google/x",
            "Caches/com.zscaler.tray/x",
            "Application Scripts/group.com.apple.calendar/x",
            "Application Scripts/group.is.workflow.shortcuts/x",
            "Application Scripts/BQR82RBBHL.com.kept.app/x",
            // installed as com.Mixed.Case: same id, different case
            "Application Support/com.mixed.case/x",
        ] {
            touch(&lib.join(p));
        }
        let got = orphans(&ctx, &ids(&["com.kept.app", "com.Mixed.Case"]));
        let names: Vec<&str> = got
            .iter()
            .map(|i| i.path.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(names.len(), 2, "{:?}", names);
        assert!(names.contains(&"com.gone.app"));
        assert!(names.contains(&"com.gone.app.savedState"));
        assert!(got.iter().all(|i| i.level() == Level::Review));
    }
}
