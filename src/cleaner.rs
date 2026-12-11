//! Disk cleaner: known reclaimable locations, project build folders, large files,
//! old downloads and applications. Sizes are measured with a parallel in-process walker
//! (no `du`/`find` subprocesses).

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::managed;
use crate::safety::{self, Ctx};
use crate::util::{self, hsize_kb, now_secs};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Safe = 0,
    Review = 1,
    Careful = 2,
    None = 3,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Safe => "SAFE",
            Level::Review => "REVIEW",
            Level::Careful => "CAREFUL",
            Level::None => "",
        }
    }
    fn from_u8(v: u8) -> Level {
        match v {
            0 => Level::Safe,
            1 => Level::Review,
            2 => Level::Careful,
            _ => Level::None,
        }
    }
}

/// contents = trash children, keep folder; dir/file = trash item; cmd = run the tool's own
/// cleanup (fallback if missing); manual = not cleanable here, `cmd` holds instructions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Contents,
    Dir,
    File,
    Cmd,
    Manual,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Eff {
    Contents,
    Dir,
    File,
    Cmd,
    Manual,
    Missing,
}

use Level::{Careful as C, Review as R, Safe as S};
use Mode::{Cmd as CMD, Contents as CON, Dir as DIR, Manual as MAN};

type Known = (
    Level,
    &'static str,
    &'static str,
    Mode,
    Option<&'static str>,
    Option<Mode>,
    &'static str,
);

pub const KNOWN: &[Known] = &[
    // General
    (
        R,
        "Trash",
        "~/.Trash",
        MAN,
        Some("press T to empty the Trash"),
        None,
        "Already-deleted files. Emptying is permanent.",
    ),
    (
        S,
        "User logs",
        "~/Library/Logs",
        CON,
        None,
        None,
        "App logs and crash reports.",
    ),
    (
        S,
        "iOS update files (IPSW)",
        "~/Library/iTunes/iPhone Software Updates",
        CON,
        None,
        None,
        "Firmware; re-downloaded when needed.",
    ),
    (
        S,
        "Mail attachments cache",
        "~/Library/Containers/com.apple.mail/Data/Library/Mail Downloads",
        CON,
        None,
        None,
        "Opened attachments; originals stay in Mail.",
    ),
    (
        C,
        "iPhone/iPad backups",
        "~/Library/Application Support/MobileSync/Backup",
        MAN,
        Some("Finder > your device > Manage Backups"),
        None,
        "Delete only backups of devices you no longer use.",
    ),
    (
        C,
        "Messages attachments",
        "~/Library/Messages/Attachments",
        MAN,
        Some("System Settings > General > Storage > Messages"),
        None,
        "Photos/videos from chats.",
    ),
    (
        C,
        "Photos library",
        "~/Pictures/Photos Library.photoslibrary",
        MAN,
        Some("Photos > Settings > iCloud > Optimize Mac Storage"),
        None,
        "Never delete this folder directly.",
    ),
    // Chat / productivity apps
    (
        R,
        "LINE data",
        "~/Library/Containers/jp.naver.line.mac/Data",
        MAN,
        Some("LINE > Settings > Chats > Delete data"),
        None,
        "Clear cached chat media inside LINE.",
    ),
    (
        S,
        "Slack cache",
        "~/Library/Application Support/Slack/Cache",
        CON,
        None,
        None,
        "Quit Slack first.",
    ),
    (
        S,
        "Slack service worker cache",
        "~/Library/Application Support/Slack/Service Worker/CacheStorage",
        CON,
        None,
        None,
        "Quit Slack first.",
    ),
    (
        S,
        "Slack (App Store) cache",
        "~/Library/Containers/com.tinyspeck.slackmacgap/Data/Library/Application Support/Slack/Cache",
        CON,
        None,
        None,
        "Quit Slack first.",
    ),
    (
        S,
        "Microsoft Teams cache",
        "~/Library/Containers/com.microsoft.teams2/Data/Library/Caches",
        CON,
        None,
        None,
        "Quit Teams first.",
    ),
    (
        S,
        "Outlook cache",
        "~/Library/Containers/com.microsoft.Outlook/Data/Library/Caches",
        CON,
        None,
        None,
        "Quit Outlook first.",
    ),
    (
        S,
        "Spotify offline cache",
        "~/Library/Application Support/Spotify/PersistentCache",
        CON,
        None,
        None,
        "Streaming cache.",
    ),
    (
        S,
        "Chrome service worker cache",
        "~/Library/Application Support/Google/Chrome/Default/Service Worker/CacheStorage",
        CON,
        None,
        None,
        "Quit Chrome first.",
    ),
    (
        S,
        "VS Code cache",
        "~/Library/Application Support/Code/Cache",
        CON,
        None,
        None,
        "Quit VS Code first.",
    ),
    (
        S,
        "VS Code CachedData",
        "~/Library/Application Support/Code/CachedData",
        CON,
        None,
        None,
        "Quit VS Code first.",
    ),
    (
        S,
        "VS Code extension VSIX cache",
        "~/Library/Application Support/Code/CachedExtensionVSIXs",
        CON,
        None,
        None,
        "Downloaded extension packages.",
    ),
    (
        R,
        "VS Code workspaceStorage",
        "~/Library/Application Support/Code/User/workspaceStorage",
        CON,
        None,
        None,
        "Per-workspace state of old projects.",
    ),
    (
        S,
        "Cursor cache",
        "~/Library/Application Support/Cursor/Cache",
        CON,
        None,
        None,
        "Quit Cursor first.",
    ),
    (
        S,
        "Cursor CachedData",
        "~/Library/Application Support/Cursor/CachedData",
        CON,
        None,
        None,
        "Quit Cursor first.",
    ),
    // Xcode / iOS
    (
        S,
        "Xcode DerivedData",
        "~/Library/Developer/Xcode/DerivedData",
        CON,
        None,
        None,
        "Build intermediates; Xcode rebuilds them.",
    ),
    (
        S,
        "Xcode iOS DeviceSupport",
        "~/Library/Developer/Xcode/iOS DeviceSupport",
        CON,
        None,
        None,
        "Debug symbols; re-copied when a device connects.",
    ),
    (
        S,
        "Xcode watchOS DeviceSupport",
        "~/Library/Developer/Xcode/watchOS DeviceSupport",
        CON,
        None,
        None,
        "Debug symbols; re-copied when needed.",
    ),
    (
        S,
        "Xcode tvOS DeviceSupport",
        "~/Library/Developer/Xcode/tvOS DeviceSupport",
        CON,
        None,
        None,
        "Debug symbols; re-copied when needed.",
    ),
    (
        S,
        "Xcode SwiftUI previews",
        "~/Library/Developer/Xcode/UserData/Previews",
        CMD,
        Some("xcrun simctl --set previews delete all"),
        Some(CON),
        "Preview simulators.",
    ),
    (
        S,
        "Xcode caches",
        "~/Library/Caches/com.apple.dt.Xcode",
        CON,
        None,
        None,
        "Quit Xcode first.",
    ),
    (
        R,
        "Xcode Archives",
        "~/Library/Developer/Xcode/Archives",
        CON,
        None,
        None,
        "Keep archives of shipped builds (dSYMs). Enter to pick individual ones.",
    ),
    (
        R,
        "Simulator devices",
        "~/Library/Developer/CoreSimulator/Devices",
        CMD,
        Some("xcrun simctl delete unavailable"),
        None,
        "Removes simulators for runtimes no longer installed.",
    ),
    (
        S,
        "Simulator caches",
        "~/Library/Developer/CoreSimulator/Caches",
        CON,
        None,
        None,
        "Regenerated.",
    ),
    (
        R,
        "Simulator runtimes",
        "/Library/Developer/CoreSimulator/Images",
        MAN,
        Some("xcrun simctl runtime list; xcrun simctl runtime delete <id>"),
        None,
        "Old iOS runtimes you no longer test on.",
    ),
    (
        S,
        "Swift Package Manager cache",
        "~/Library/Caches/org.swift.swiftpm",
        CON,
        None,
        None,
        "Re-fetched on next resolve.",
    ),
    (
        S,
        "CocoaPods cache",
        "~/Library/Caches/CocoaPods",
        CMD,
        Some("pod cache clean --all"),
        Some(CON),
        "Re-downloaded on pod install.",
    ),
    (
        R,
        "CocoaPods specs repo",
        "~/.cocoapods/repos",
        CMD,
        Some("pod repo remove trunk"),
        None,
        "Legacy git specs repo; the CDN is used by default now.",
    ),
    (
        S,
        "Carthage cache",
        "~/Library/Caches/org.carthage.CarthageKit",
        CON,
        None,
        None,
        "Re-downloaded when needed.",
    ),
    // Android / JVM
    (
        S,
        "Gradle caches",
        "~/.gradle/caches",
        DIR,
        None,
        None,
        "Stop Gradle daemons first. First build afterwards is slower.",
    ),
    (
        S,
        "Gradle daemon logs",
        "~/.gradle/daemon",
        DIR,
        None,
        None,
        "Old daemon logs.",
    ),
    (
        R,
        "Gradle wrapper distributions",
        "~/.gradle/wrapper/dists",
        CON,
        None,
        None,
        "Old Gradle versions; re-downloaded per project.",
    ),
    (
        R,
        "Android emulators (AVD)",
        "~/.android/avd",
        MAN,
        Some("Android Studio > Device Manager"),
        None,
        "Delete emulators you don't use.",
    ),
    (
        S,
        "Android build cache",
        "~/.android/cache",
        DIR,
        None,
        None,
        "Regenerated.",
    ),
    (
        R,
        "Android system images",
        "~/Library/Android/sdk/system-images",
        MAN,
        Some("Android Studio > SDK Manager"),
        None,
        "Emulator images for old API levels.",
    ),
    (
        R,
        "Android NDK versions",
        "~/Library/Android/sdk/ndk",
        MAN,
        Some("Android Studio > SDK Manager > SDK Tools"),
        None,
        "Keep only versions your projects use.",
    ),
    (
        R,
        "Kotlin/Native (.konan)",
        "~/.konan",
        DIR,
        None,
        None,
        "KMP toolchains; re-downloaded.",
    ),
    (
        R,
        "Maven repository",
        "~/.m2/repository",
        DIR,
        None,
        None,
        "Re-downloaded on next build.",
    ),
    // JS / Python / others
    (
        S,
        "npm cache",
        "~/.npm",
        CMD,
        Some("npm cache clean --force"),
        Some(CON),
        "Re-downloaded on install.",
    ),
    (
        S,
        "Yarn v1 cache",
        "~/Library/Caches/Yarn",
        CMD,
        Some("yarn cache clean"),
        Some(CON),
        "Re-downloaded on install.",
    ),
    (
        S,
        "Yarn Berry cache",
        "~/.yarn/berry/cache",
        CON,
        None,
        None,
        "Re-downloaded on install.",
    ),
    (
        S,
        "pnpm store",
        "~/Library/pnpm/store",
        CMD,
        Some("pnpm store prune"),
        None,
        "Removes unreferenced packages.",
    ),
    (
        S,
        "pnpm store",
        "~/.local/share/pnpm/store",
        CMD,
        Some("pnpm store prune"),
        None,
        "Removes unreferenced packages.",
    ),
    (
        S,
        "Bun cache",
        "~/.bun/install/cache",
        CMD,
        Some("bun pm cache rm"),
        Some(CON),
        "Re-downloaded on install.",
    ),
    (
        R,
        "nvm Node versions",
        "~/.nvm/versions",
        MAN,
        Some("nvm ls; nvm uninstall <version>  (or Enter to browse)"),
        None,
        "Keep the versions you use.",
    ),
    (
        S,
        "Playwright browsers",
        "~/Library/Caches/ms-playwright",
        CMD,
        Some("npx playwright uninstall --all"),
        Some(CON),
        "Reinstall with: npx playwright install",
    ),
    (
        S,
        "Cypress binaries",
        "~/Library/Caches/Cypress",
        CMD,
        Some("npx cypress cache clear"),
        Some(CON),
        "Re-downloaded on install.",
    ),
    (
        S,
        "pip cache",
        "~/Library/Caches/pip",
        CMD,
        Some("pip3 cache purge"),
        Some(CON),
        "Re-downloaded on install.",
    ),
    (
        S,
        "uv cache",
        "~/.cache/uv",
        CMD,
        Some("uv cache clean"),
        Some(CON),
        "Re-downloaded on install.",
    ),
    (
        R,
        "pyenv Python versions",
        "~/.pyenv/versions",
        MAN,
        Some("pyenv versions; pyenv uninstall <version>"),
        None,
        "Keep the versions you use.",
    ),
    (
        S,
        "Conda package cache",
        "~/miniconda3/pkgs",
        CMD,
        Some("conda clean --all -y"),
        Some(CON),
        "Downloaded package tarballs.",
    ),
    (
        S,
        "Conda package cache",
        "~/anaconda3/pkgs",
        CMD,
        Some("conda clean --all -y"),
        Some(CON),
        "Downloaded package tarballs.",
    ),
    (
        S,
        "Conda package cache",
        "~/miniforge3/pkgs",
        CMD,
        Some("conda clean --all -y"),
        Some(CON),
        "Downloaded package tarballs.",
    ),
    (
        S,
        "Conda package cache",
        "~/opt/miniconda3/pkgs",
        CMD,
        Some("conda clean --all -y"),
        Some(CON),
        "Downloaded package tarballs.",
    ),
    (
        R,
        "Hugging Face models",
        "~/.cache/huggingface",
        CMD,
        Some("huggingface-cli delete-cache"),
        None,
        "Interactive picker for downloaded models.",
    ),
    (
        R,
        "Ollama models",
        "~/.ollama/models",
        MAN,
        Some("ollama list; ollama rm <model>"),
        None,
        "Local LLM weights.",
    ),
    (
        R,
        "LM Studio models",
        "~/.lmstudio/models",
        MAN,
        Some("Enter to browse and trash individual models"),
        None,
        "Local LLM weights.",
    ),
    (
        R,
        "LM Studio models (old path)",
        "~/.cache/lm-studio",
        MAN,
        Some("Enter to browse and trash individual models"),
        None,
        "Local LLM weights.",
    ),
    (
        S,
        "Go module cache",
        "~/go/pkg/mod",
        CMD,
        Some("go clean -modcache"),
        None,
        "Re-downloaded on build.",
    ),
    (
        S,
        "Go build cache",
        "~/Library/Caches/go-build",
        CMD,
        Some("go clean -cache"),
        Some(CON),
        "Rebuilt on next build.",
    ),
    (
        S,
        "Cargo registry",
        "~/.cargo/registry",
        CON,
        None,
        None,
        "Re-downloaded on build.",
    ),
    (
        R,
        "Rust toolchains",
        "~/.rustup/toolchains",
        MAN,
        Some("rustup toolchain list; rustup toolchain uninstall <name>"),
        None,
        "Keep the toolchains you use.",
    ),
    (
        S,
        "Flutter/Dart pub cache",
        "~/.pub-cache",
        CMD,
        Some("flutter pub cache clean --force"),
        Some(CON),
        "Re-downloaded on pub get.",
    ),
    (
        S,
        "Homebrew cache",
        "~/Library/Caches/Homebrew",
        CMD,
        Some("brew cleanup --prune=all"),
        Some(CON),
        "Old bottles and downloads.",
    ),
    // Containers / VMs
    (
        R,
        "Docker Desktop data",
        "~/Library/Containers/com.docker.docker/Data",
        CMD,
        Some("docker system prune -a"),
        None,
        "Unused images/containers. Docker asks before deleting.",
    ),
    (
        R,
        "OrbStack data",
        "~/Library/Group Containers/HUAQ24HBR6.dev.orbstack",
        CMD,
        Some("docker system prune -a"),
        None,
        "Unused images/containers.",
    ),
    (
        R,
        "Colima VMs",
        "~/.colima",
        MAN,
        Some("colima list; colima delete <profile>"),
        None,
        "Container VM disks.",
    ),
];

/// Cleanup commands that need a real terminal (interactive pickers / prompts): run with the
/// TUI suspended instead of in the in-app output view, where stdin is closed.
const NEEDS_TTY: &[&str] = &["huggingface-cli delete-cache"];

pub fn needs_tty(cmd: &str) -> bool {
    NEEDS_TTY.contains(&cmd.trim())
}

const INSTALLER_EXT: &[&str] = &[".dmg", ".pkg", ".iso", ".xip", ".ipsw"];
const APP_UNUSED_DAYS: i64 = 180;
const UNKNOWN: u64 = u64::MAX;

// ------------------------------------------------------------------ item

pub struct Item {
    pub label: String,
    pub path: String,
    pub mode: Mode,
    pub cmd: Option<String>,
    pub fallback: Option<Mode>,
    pub note: String,
    pub isdir: bool,
    level: AtomicU8,
    kb: AtomicU64,
    extra: Mutex<String>,
    selected: AtomicBool,
    gone: AtomicBool,
}

impl Item {
    pub fn new(
        label: impl Into<String>,
        path: impl Into<String>,
        level: Level,
        mode: Mode,
    ) -> Item {
        let path = path.into();
        let isdir = fs::symlink_metadata(&path)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        Item {
            label: label.into(),
            path,
            mode,
            cmd: None,
            fallback: None,
            note: String::new(),
            isdir,
            level: AtomicU8::new(level as u8),
            kb: AtomicU64::new(UNKNOWN),
            extra: Mutex::new(String::new()),
            selected: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        }
    }
    /// Like `new` when the caller already knows whether it is a directory (no lstat).
    pub fn with_isdir(
        label: impl Into<String>,
        path: impl Into<String>,
        level: Level,
        mode: Mode,
        isdir: bool,
    ) -> Item {
        Item {
            label: label.into(),
            path: path.into(),
            mode,
            cmd: None,
            fallback: None,
            note: String::new(),
            isdir,
            level: AtomicU8::new(level as u8),
            kb: AtomicU64::new(UNKNOWN),
            extra: Mutex::new(String::new()),
            selected: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        }
    }
    pub fn note(mut self, n: &str) -> Item {
        self.note = n.into();
        self
    }
    pub fn extra(self, e: impl Into<String>) -> Item {
        *self.extra.lock().unwrap() = e.into();
        self
    }
    pub fn kb_init(self, kb: u64) -> Item {
        self.kb.store(kb, Ordering::Relaxed);
        self
    }

    pub fn kb(&self) -> Option<u64> {
        match self.kb.load(Ordering::Relaxed) {
            UNKNOWN => None,
            v => Some(v),
        }
    }
    pub fn set_kb(&self, kb: Option<u64>) {
        self.kb.store(kb.unwrap_or(UNKNOWN), Ordering::Relaxed);
    }
    pub fn level(&self) -> Level {
        Level::from_u8(self.level.load(Ordering::Relaxed))
    }
    pub fn set_level(&self, l: Level) {
        self.level.store(l as u8, Ordering::Relaxed);
    }
    pub fn set_extra(&self, e: impl Into<String>) {
        *self.extra.lock().unwrap() = e.into();
    }
    pub fn get_extra(&self) -> String {
        self.extra.lock().unwrap().clone()
    }
    pub fn selected(&self) -> bool {
        self.selected.load(Ordering::Relaxed)
    }
    pub fn set_selected(&self, v: bool) {
        self.selected.store(v, Ordering::Relaxed);
    }
    pub fn gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }
    pub fn set_gone(&self, v: bool) {
        self.gone.store(v, Ordering::Relaxed);
    }

    pub fn effective(&self) -> Eff {
        match self.mode {
            Mode::Contents => Eff::Contents,
            Mode::Dir => Eff::Dir,
            Mode::File => Eff::File,
            Mode::Manual => Eff::Manual,
            Mode::Cmd => {
                let bin = self
                    .cmd
                    .as_deref()
                    .and_then(|c| c.split_whitespace().next())
                    .unwrap_or("");
                if util::which(bin).is_some() {
                    Eff::Cmd
                } else {
                    match self.fallback {
                        Some(Mode::Contents) => Eff::Contents,
                        Some(Mode::Dir) => Eff::Dir,
                        Some(Mode::File) => Eff::File,
                        _ => Eff::Missing,
                    }
                }
            }
        }
    }

    pub fn describe(&self, ctx: &Ctx) -> String {
        let cmd = self.cmd.clone().unwrap_or_default();
        match self.effective() {
            Eff::Contents => "Clean: move everything inside to Trash.".into(),
            Eff::Dir | Eff::File => {
                if ctx.can_trash(&self.path) {
                    "Clean: move to Trash.".into()
                } else {
                    "Protected location - cannot clean here.".into()
                }
            }
            Eff::Cmd => format!("Clean: run `{}`.", cmd),
            Eff::Missing => format!(
                "Needs `{}` (not installed).",
                cmd.split_whitespace().next().unwrap_or("")
            ),
            Eff::Manual => format!("Manual: {}.", cmd),
        }
    }
}

pub type Shared = Arc<Mutex<Vec<Arc<Item>>>>;

// ------------------------------------------------------------------ sizes

pub static PENDING: AtomicUsize = AtomicUsize::new(0);

pub fn file_kb(p: &str) -> u64 {
    fs::symlink_metadata(p)
        .map(|m| m.blocks() * 512 / 1024)
        .unwrap_or(0)
}

/// Like `du -sk`: allocated blocks, symlinks not followed, hard links counted once.
pub fn dir_kb(p: &Path) -> u64 {
    dir_kb_cancel(p, None).unwrap_or(0)
}

/// `dir_kb` that gives up (`None`) as soon as `cancel` is set.
pub fn dir_kb_cancel(p: &Path, cancel: Option<&AtomicBool>) -> Option<u64> {
    let Ok(md) = fs::symlink_metadata(p) else {
        return Some(0);
    };
    let seen = Mutex::new(HashSet::new());
    let mut bytes = md.blocks() * 512;
    if md.is_dir() {
        bytes += walk_bytes(p, &seen, cancel);
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    Some(bytes / 1024)
}

/// A directory's entries as (path, file type), with the directory closed again. A `DirEntry`
/// keeps its directory's descriptor open, so holding entries while recursing in parallel
/// keeps (depth x threads) descriptors open per walk: several walks at once ran out of them
/// (macOS default limit: 256) and `read_dir` failed, silently skipping whole subtrees.
fn dir_entries(p: &Path) -> Option<Vec<(PathBuf, Option<fs::FileType>)>> {
    let rd = fs::read_dir(p).ok()?;
    Some(
        rd.filter_map(Result::ok)
            .map(|e| (e.path(), e.file_type().ok()))
            .collect(),
    )
}

fn walk_bytes(p: &Path, seen: &Mutex<HashSet<(u64, u64)>>, cancel: Option<&AtomicBool>) -> u64 {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return 0;
    }
    let Some(ents) = dir_entries(p) else { return 0 };
    ents.par_iter()
        .map(|(path, _)| {
            let Ok(md) = fs::symlink_metadata(path) else {
                return 0;
            }; // lstat: no links
            if !md.is_dir() && md.nlink() > 1 && !seen.lock().unwrap().insert((md.dev(), md.ino()))
            {
                return 0;
            }
            let mut b = md.blocks() * 512;
            if md.is_dir() {
                b += walk_bytes(path, seen, cancel);
            }
            b
        })
        .sum()
}

/// Recent folder sizes by path, so Browse doesn't walk the same tree again when the user
/// drills down or goes back. Explicit re-measures (`r`, after cleaning) always walk.
static SIZES: Mutex<Option<HashMap<String, (u64, Instant)>>> = Mutex::new(None);
const SIZE_TTL: Duration = Duration::from_secs(120);

fn cached_size(path: &str) -> Option<u64> {
    let g = SIZES.lock().unwrap();
    g.as_ref()?
        .get(path)
        .filter(|(_, t)| t.elapsed() < SIZE_TTL)
        .map(|(kb, _)| *kb)
}

fn store_size(path: &str, kb: u64) {
    let mut g = SIZES.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if m.len() > 50_000 {
        m.retain(|_, (_, t)| t.elapsed() < SIZE_TTL);
    }
    m.insert(path.to_string(), (kb, Instant::now()));
}

pub fn measure(it: &Arc<Item>) {
    measure_group(vec![it.clone()], None);
}

/// Measure several items that share one path with a single walk. With `cancel`, the walk
/// stops when it is set (the Browse level was left) and the items stay unmeasured.
pub fn measure_group(items: Vec<Arc<Item>>, cancel: Option<Arc<AtomicBool>>) {
    let Some(first) = items.first().cloned() else {
        return;
    };
    for it in &items {
        it.set_kb(None);
    }
    PENDING.fetch_add(1, Ordering::Relaxed);
    rayon::spawn(move || {
        let kb = if first.isdir {
            dir_kb_cancel(Path::new(&first.path), cancel.as_deref())
        } else {
            Some(file_kb(&first.path))
        };
        if let Some(kb) = kb {
            if first.isdir {
                store_size(&first.path, kb);
            }
            for it in &items {
                it.set_kb(Some(kb));
            }
        }
        PENDING.fetch_sub(1, Ordering::Relaxed);
    });
}

// ------------------------------------------------------------------ scanner

#[derive(Clone, Debug)]
pub struct Opts {
    pub days: u64,
    pub large_mb: u64,
    pub quick: bool,
}

pub struct Scanner {
    pub cands: Shared,
    pub projects: Shared,
    pub large: Shared,
    pub downloads: Shared,
    pub apps: Shared,
    pub status: Arc<Mutex<String>>,
    pub done: Arc<AtomicBool>,
    pub started: bool,
    pub opts: Opts,
}

impl Scanner {
    pub fn new(opts: Opts) -> Scanner {
        Scanner {
            cands: Default::default(),
            projects: Default::default(),
            large: Default::default(),
            downloads: Default::default(),
            apps: Default::default(),
            status: Arc::new(Mutex::new("Not started".into())),
            done: Arc::new(AtomicBool::new(false)),
            started: false,
            opts,
        }
    }

    pub fn lists(&self) -> [&Shared; 5] {
        [
            &self.cands,
            &self.projects,
            &self.large,
            &self.downloads,
            &self.apps,
        ]
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> String {
        self.status.lock().unwrap().clone()
    }

    pub fn start(&mut self, ctx: &'static Ctx) {
        if self.started {
            return;
        }
        self.started = true;
        let (c, p, l, d, a) = (
            self.cands.clone(),
            self.projects.clone(),
            self.large.clone(),
            self.downloads.clone(),
            self.apps.clone(),
        );
        let status = self.status.clone();
        let done = self.done.clone();
        let opts = self.opts.clone();
        std::thread::spawn(move || {
            let set = |s: &str| *status.lock().unwrap() = s.to_string();
            set("Measuring caches and developer folders...");
            scan_known(ctx, &c);
            set("Finding project build folders (node_modules, Pods...)...");
            scan_projects(ctx, &opts, &p);
            set("Checking Downloads...");
            scan_downloads(ctx, &opts, &d);
            if !opts.quick {
                set("Searching for large files...");
                scan_large(ctx, &opts, &l);
                set("Measuring applications...");
                scan_apps(ctx, &a);
            }
            set(if opts.quick {
                "Scan complete (quick: no large files / apps)"
            } else {
                "Scan complete"
            });
            done.store(true, Ordering::Relaxed);
        });
    }
}

fn push(list: &Shared, it: Item, measure_it: bool) {
    let it = Arc::new(it);
    if measure_it {
        measure(&it);
    }
    list.lock().unwrap().push(it);
}

pub fn scan_known(ctx: &Ctx, out: &Shared) {
    let mut seen = HashSet::new();
    for (lvl, label, p, mode, cmd, fb, note) in KNOWN {
        let p = ctx.expand(p);
        if seen.contains(&p) || !safety::lexists(&p) {
            continue;
        }
        seen.insert(p.clone());
        let mut it = Item::new(*label, p, *lvl, *mode).note(note);
        it.cmd = cmd.map(String::from);
        it.fallback = *fb;
        push(out, it, true);
    }
    for (base, lvl, prefix, note) in [
        (
            ctx.lib("Caches"),
            Level::Safe,
            "App cache",
            "App cache; regenerated. Quit the app first.",
        ),
        (
            ctx.home_join(".cache"),
            Level::Review,
            "~/.cache",
            "Tool cache; usually regenerated.",
        ),
    ] {
        let Ok(rd) = fs::read_dir(&base) else {
            continue;
        };
        let mut names: Vec<String> = rd
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for n in names {
            let p = format!("{}/{}", base, n);
            if seen.contains(&p) || safety::is_symlink(&p) {
                continue;
            }
            seen.insert(p.clone());
            let mode = if Path::new(&p).is_dir() {
                Mode::Dir
            } else {
                Mode::File
            };
            push(
                out,
                Item::new(format!("{}: {}", prefix, n), p, lvl, mode).note(note),
                true,
            );
        }
    }
}

const PROJECT_NAMES: &[&str] = &[
    "node_modules",
    "Pods",
    ".next",
    ".turbo",
    ".expo",
    ".venv",
    "venv",
    ".gradle",
    ".dart_tool",
    "DerivedData",
    "target",
    ".build",
    "__pycache__",
    ".parcel-cache",
    ".svelte-kit",
    ".nuxt",
];
/// Folder names that only count with a sibling marker file (too generic on their own).
const NEEDS_MARKER: &[(&str, &[&str])] = &[
    ("target", &["Cargo.toml", "pom.xml"]),
    (".build", &["Package.swift"]),
    (
        "venv",
        &[
            "pyproject.toml",
            "requirements.txt",
            "setup.py",
            "Pipfile",
            "manage.py",
        ],
    ),
];
const PROJECT_PRUNE: &[&str] = &[
    "Library",
    ".Trash",
    ".gradle",
    ".npm",
    ".cache",
    ".cargo",
    "go",
    ".pub-cache",
    ".m2",
    ".android",
    ".nvm",
    ".pyenv",
    ".rustup",
    ".docker",
    ".orbstack",
    ".colima",
];

pub fn scan_projects(ctx: &Ctx, opts: &Opts, out: &Shared) {
    let prune: HashSet<PathBuf> = PROJECT_PRUNE
        .iter()
        .map(|p| PathBuf::from(ctx.home_join(p)))
        .collect();
    let now = now_secs() as i64;
    let found = |p: PathBuf| {
        let proj = p.parent().unwrap_or(Path::new("/")).to_path_buf();
        let mut newest: i64 = 0;
        for r in [
            "",
            "package.json",
            "Podfile",
            "build.gradle",
            "build.gradle.kts",
            "pubspec.yaml",
            "pyproject.toml",
            "Cargo.toml",
            "Package.swift",
            ".git/index",
            "../.git/index",
        ] {
            let f = if r.is_empty() {
                proj.clone()
            } else {
                proj.join(r)
            };
            if let Ok(m) = fs::metadata(&f) {
                newest = newest.max(m.mtime());
            }
        }
        let age = if newest > 0 {
            (now - newest) / 86400
        } else {
            9999
        };
        let inactive = age > opts.days as i64;
        let ps = p.to_string_lossy().into_owned();
        let it = Item::new(
            ctx.tilde(&ps),
            ps,
            if inactive { Level::Safe } else { Level::Review },
            Mode::Dir,
        )
        .note(if inactive {
            "Inactive project: reinstall dependencies when you return."
        } else {
            "Active project: deleting forces a reinstall/rebuild."
        })
        .extra(format!("idle {}d", age));
        push(out, it, true);
    };
    walk_projects(Path::new(&ctx.home), 1, &prune, &found);
}

fn walk_projects(
    dir: &Path,
    depth: usize,
    prune: &HashSet<PathBuf>,
    found: &(dyn Fn(PathBuf) + Sync),
) {
    let Some(ents) = dir_entries(dir) else { return };
    ents.into_par_iter().for_each(|(path, ft)| {
        if !ft.is_some_and(|t| t.is_dir()) {
            return;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if prune.contains(&path) || name.ends_with(".photoslibrary") || name.ends_with(".app") {
            return;
        }
        if PROJECT_NAMES.contains(&name.as_str()) {
            let ok = match NEEDS_MARKER.iter().find(|(n, _)| *n == name) {
                Some((_, markers)) => markers.iter().any(|m| dir.join(m).exists()),
                None => true,
            };
            if ok {
                found(path);
                return;
            }
        }
        if depth < 8 {
            walk_projects(&path, depth + 1, prune, found);
        }
    });
}

pub fn scan_downloads(ctx: &Ctx, opts: &Opts, out: &Shared) {
    let base = ctx.home_join("Downloads");
    let now = now_secs() as i64;
    let mut stack = vec![(PathBuf::from(&base), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.filter_map(Result::ok) {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(md) = e.metadata() else { continue };
            let p = e.path().to_string_lossy().into_owned();
            if md.is_dir() {
                if depth < 2 && !name.ends_with(".app") {
                    stack.push((e.path(), depth + 1));
                }
                continue;
            }
            let kb = md.blocks() * 512 / 1024;
            let age = (now - md.mtime()) / 86400;
            let lower = name.to_ascii_lowercase();
            if INSTALLER_EXT.iter().any(|x| lower.ends_with(x)) {
                push(
                    out,
                    Item::new(ctx.tilde(&p), p, Level::Safe, Mode::File)
                        .kb_init(kb)
                        .extra("installer")
                        .note("Installer; not needed once the app is installed."),
                    false,
                );
            } else if age > opts.days as i64 && kb >= 1024 {
                push(
                    out,
                    Item::new(ctx.tilde(&p), p, Level::Review, Mode::File)
                        .kb_init(kb)
                        .extra(format!("{}d old", age))
                        .note("Old download; check before deleting."),
                    false,
                );
            }
        }
    }
}

pub fn scan_large(ctx: &Ctx, opts: &Opts, out: &Shared) {
    let Ok(home_md) = fs::metadata(&ctx.home) else {
        return;
    };
    let prune: HashSet<PathBuf> = [ctx.lib("Containers/com.docker.docker"), ctx.trash.clone()]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let min = opts.large_mb * 1024 * 1024;
    let f = |p: PathBuf, md: fs::Metadata| {
        let kb = md.blocks() * 512 / 1024;
        if kb < opts.large_mb * 1024 {
            return; // iCloud-evicted / sparse
        }
        let ps = p.to_string_lossy().into_owned();
        push(
            out,
            Item::new(ctx.tilde(&ps), ps, Level::Review, Mode::File)
                .kb_init(kb)
                .extra(util::fmt_date(md.mtime().max(0) as u64))
                .note("Large file; check what it is before deleting."),
            false,
        );
    };
    walk_large(Path::new(&ctx.home), home_md.dev(), min, &prune, &f);
}

fn walk_large(
    dir: &Path,
    dev: u64,
    min: u64,
    prune: &HashSet<PathBuf>,
    f: &(dyn Fn(PathBuf, fs::Metadata) + Sync),
) {
    let Some(ents) = dir_entries(dir) else { return };
    ents.into_par_iter().for_each(|(path, _)| {
        let Ok(md) = fs::symlink_metadata(&path) else {
            return;
        };
        if md.is_dir() {
            if md.dev() != dev
                || prune.contains(&path)
                || path.to_string_lossy().ends_with(".photoslibrary")
            {
                return;
            }
            walk_large(&path, dev, min, prune, f);
        } else if md.is_file() && md.size() >= min {
            f(path, md);
        }
    });
}

pub fn scan_apps(ctx: &Ctx, out: &Shared) {
    let mut paths: Vec<String> = Vec::new();
    let mut add_dir = |d: &str, nested: bool| {
        let Ok(rd) = fs::read_dir(d) else { return };
        for e in rd.filter_map(Result::ok) {
            let p = e.path().to_string_lossy().into_owned();
            if p.ends_with(".app") {
                paths.push(p);
            } else if nested
                && e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && let Ok(rd2) = fs::read_dir(&p)
            {
                for e2 in rd2.filter_map(Result::ok) {
                    let p2 = e2.path().to_string_lossy().into_owned();
                    if p2.ends_with(".app") {
                        paths.push(p2);
                    }
                }
            }
        }
    };
    add_dir("/Applications", true);
    add_dir(&ctx.home_join("Applications"), false);
    paths.sort();

    // one mdls call for all apps: values are NUL-separated, in order
    let mut used: Vec<Option<i64>> = vec![None; paths.len()];
    for (ci, chunk) in paths.chunks(200).enumerate() {
        let mut argv = vec!["mdls", "-raw", "-name", "kMDItemLastUsedDate"];
        argv.extend(chunk.iter().map(|s| s.as_str()));
        if let Some(o) = util::output(&argv) {
            for (i, v) in o.split('\0').enumerate().take(chunk.len()) {
                used[ci * 200 + i] = util::parse_date_days(v);
            }
        }
    }
    let today = (now_secs() / 86400) as i64;
    for (p, u) in paths.into_iter().zip(used) {
        let name = Path::new(&p)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let managed = managed::is_managed_name(&name)
            || managed::bundle_id(&p).is_some_and(|b| managed::is_managed_id(&b));
        let (level, note) = if managed {
            (
                Level::Careful,
                "Company-managed / security software. Do not remove.",
            )
        } else {
            (Level::None, "Use the app's own uninstaller if it has one.")
        };
        let extra = match u {
            Some(d) => {
                let (y, m, dd) = util::civil_from_days(d);
                format!("used {:04}-{:02}-{:02}", y, m, dd)
            }
            None => "used ?".into(),
        };
        let it = Item::new(name, p, level, Mode::Dir).note(note).extra(extra);
        if !managed && u.is_some_and(|d| today - d > APP_UNUSED_DAYS) {
            it.set_level(Level::Review);
        }
        push(out, it, true);
    }
}

// ------------------------------------------------------------------ browse

pub fn list_dir(
    ctx: &Ctx,
    path: &str,
    parent_level: Level,
    cancel: Arc<AtomicBool>,
) -> Result<Vec<Arc<Item>>, String> {
    let rd = fs::read_dir(path)
        .map_err(|e| format!("Cannot open {}: {} (Full Disk Access?)", ctx.tilde(path), e))?;
    let mut items = Vec::new();
    // one lstat per entry (DirEntry::metadata does not follow links)
    let mut ents: Vec<(String, Option<fs::Metadata>)> = rd
        .filter_map(Result::ok)
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().ok(),
            )
        })
        .collect();
    ents.sort_by(|a, b| a.0.cmp(&b.0));
    let level = if matches!(parent_level, Level::Safe | Level::Careful) {
        parent_level
    } else {
        Level::None
    };
    for (n, md) in ents {
        let p = if path == "/" {
            format!("/{}", n)
        } else {
            format!("{}/{}", path, n)
        };
        let isdir = md.as_ref().is_some_and(|m| m.is_dir());
        let mut it = Item::with_isdir(
            if isdir { format!("{}/", n) } else { n },
            p,
            level,
            if isdir { Mode::Dir } else { Mode::File },
            isdir,
        );
        if managed::is_managed_path(&it.path) {
            it.set_level(Level::Careful);
            it.note = "Company-managed / security software. Do not remove.".into();
        }
        let it = Arc::new(it);
        if isdir {
            match cached_size(&it.path) {
                Some(kb) => it.set_kb(Some(kb)),
                None => measure_group(vec![it.clone()], Some(cancel.clone())),
            }
        } else {
            it.set_kb(Some(md.map(|m| m.blocks() * 512 / 1024).unwrap_or(0)));
        }
        items.push(it);
    }
    Ok(items)
}

// ------------------------------------------------------------------ clean plan

pub struct Plan {
    pub trash: Vec<(Arc<Item>, Eff)>,
    pub cmds: Vec<Arc<Item>>,
    pub skipped: Vec<String>,
}

impl Plan {
    pub fn build(ctx: &Ctx, mut targets: Vec<Arc<Item>>) -> Plan {
        // parents before children; drop items already covered by a kept parent (or a
        // duplicate path) by looking up each item's ancestors: O(n * depth), not O(n^2)
        targets.sort_by_key(|i| i.path.len());
        let mut kept: Vec<Arc<Item>> = Vec::new();
        let mut kept_paths: HashSet<String> = HashSet::new();
        for it in targets {
            let covered = std::iter::successors(Some(Path::new(&it.path)), |p| p.parent())
                .any(|a| a.to_str().is_some_and(|s| kept_paths.contains(s)));
            if !covered {
                kept_paths.insert(it.path.clone());
                kept.push(it);
            }
        }
        let mut plan = Plan {
            trash: vec![],
            cmds: vec![],
            skipped: vec![],
        };
        for it in kept {
            match it.effective() {
                Eff::Manual => plan.skipped.push(format!(
                    "{} (manual: {})",
                    it.label,
                    it.cmd.clone().unwrap_or_default()
                )),
                Eff::Missing => plan.skipped.push(format!(
                    "{} (`{}` not installed)",
                    it.label,
                    it.cmd
                        .as_deref()
                        .and_then(|c| c.split_whitespace().next())
                        .unwrap_or("")
                )),
                Eff::Cmd => plan.cmds.push(it),
                m => {
                    if !ctx.can_trash(&it.path) {
                        plan.skipped
                            .push(format!("{} (protected location)", ctx.tilde(&it.path)));
                    } else if managed::is_managed_path(&it.path) {
                        plan.skipped.push(format!(
                            "{} (company-managed - not touched)",
                            ctx.tilde(&it.path)
                        ));
                    } else if it.level() == Level::Careful {
                        plan.skipped
                            .push(format!("{} (CAREFUL - remove it yourself)", it.label));
                    } else {
                        plan.trash.push((it, m));
                    }
                }
            }
        }
        plan
    }

    pub fn is_empty(&self) -> bool {
        self.trash.is_empty() && self.cmds.is_empty()
    }

    pub fn trash_kb(&self) -> u64 {
        self.trash.iter().map(|(i, _)| i.kb().unwrap_or(0)).sum()
    }

    pub fn lines(&self, ctx: &Ctx) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.trash.is_empty() {
            lines.push(format!(
                "Move to Trash: {} item(s), {}",
                self.trash.len(),
                hsize_kb(Some(self.trash_kb()))
            ));
            for (it, m) in self.trash.iter().take(8) {
                lines.push(format!(
                    "   {:>9}  {}{}",
                    hsize_kb(it.kb()),
                    ctx.tilde(&it.path),
                    if *m == Eff::Contents { "/*" } else { "" }
                ));
            }
            if self.trash.len() > 8 {
                lines.push(format!("   ... and {} more", self.trash.len() - 8));
            }
        }
        if !self.cmds.is_empty() {
            lines.push(format!("Run cleanup commands ({}):", self.cmds.len()));
            for it in self.cmds.iter().take(6) {
                lines.push(format!("   $ {}", it.cmd.clone().unwrap_or_default()));
            }
        }
        if !self.skipped.is_empty() {
            let s = self.skipped.join("; ");
            lines.push(format!(
                "Skipped: {} ({})",
                self.skipped.len(),
                s.chars().take(80).collect::<String>()
            ));
        }
        if self.trash.iter().any(|(i, _)| i.level() != Level::Safe)
            || self.cmds.iter().any(|i| i.level() != Level::Safe)
        {
            lines.push(String::new());
            lines.push("! Some items are not SAFE. Check them first.".into());
        }
        lines
    }

    /// Paths to move to Trash ("contents" items expand to their children).
    pub fn trash_paths(&self, ctx: &Ctx, errors: &mut Vec<String>) -> Vec<String> {
        let mut paths = Vec::new();
        for (it, m) in &self.trash {
            if *m == Eff::Contents && safety::is_symlink(&it.path) {
                // read_dir would follow it and empty whatever folder it points to
                errors.push(format!(
                    "{}: is a symlink to another folder, skipped",
                    ctx.tilde(&it.path)
                ));
            } else if *m == Eff::Contents {
                match fs::read_dir(&it.path) {
                    Ok(rd) => {
                        for e in rd.filter_map(Result::ok) {
                            let k = e.path().to_string_lossy().into_owned();
                            if ctx.can_trash(&k) && !managed::is_managed_path(&k) {
                                paths.push(k);
                            }
                        }
                    }
                    Err(e) => errors.push(format!("{}: {}", ctx.tilde(&it.path), e)),
                }
            } else {
                paths.push(it.path.clone());
            }
        }
        paths
    }
}

/// Shell script with every command commented out, for review.
pub fn export_script(ctx: &Ctx, sel: &[Arc<Item>]) -> std::io::Result<String> {
    use std::io::Write;
    let desktop = ctx.home_join("Desktop");
    let dir = if Path::new(&desktop).is_dir() {
        desktop
    } else {
        ctx.home.clone()
    };
    let path = format!("{}/cleanup-selected-{}.sh", dir, util::timestamp());
    let mut f = fs::File::create(&path)?;
    writeln!(f, "#!/bin/bash\n# Generated by mac-doctor")?;
    writeln!(
        f,
        "# Every command is commented out. Uncomment what you want, then run: bash {}\n",
        util::shell_quote(
            Path::new(&path)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap_or("script.sh")
        )
    )?;
    let mut sel: Vec<&Arc<Item>> = sel.iter().collect();
    // sizes change while measuring: read each key once (an inconsistent sort panics)
    sel.sort_by_cached_key(|i| std::cmp::Reverse(i.kb().unwrap_or(0)));
    for it in sel {
        let lvl = if it.level() == Level::None {
            "-"
        } else {
            it.level().as_str()
        };
        writeln!(
            f,
            "# ---- [{}] {}  {}",
            lvl,
            hsize_kb(it.kb()),
            util::oneline(&it.label)
        )?;
        let m = it.effective();
        let has_nl = it.path.contains(['\n', '\r']);
        match m {
            Eff::Contents | Eff::Dir | Eff::File if has_nl => writeln!(
                f,
                "#   (skipped: path contains a line break) {}\n",
                util::oneline(&it.path)
            )?,
            Eff::Contents => writeln!(f, "# rm -rf {}/*\n", util::shell_quote(&it.path))?,
            Eff::Dir | Eff::File => writeln!(f, "# rm -rf {}\n", util::shell_quote(&it.path))?,
            Eff::Cmd => writeln!(f, "# {}\n", util::oneline(it.cmd.as_deref().unwrap_or("")))?,
            _ => writeln!(
                f,
                "#   (manual) {}\n",
                util::oneline(it.cmd.as_deref().unwrap_or(""))
            )?,
        }
    }
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn trash_entry_is_manual() {
        let t = KNOWN.iter().find(|k| k.2 == "~/.Trash").unwrap();
        assert_eq!(
            t.3,
            Mode::Manual,
            "Trash must never be cleanable via select-all"
        );
        assert!(
            KNOWN
                .iter()
                .all(|k| k.0 != Level::Safe || k.3 != Mode::Manual || k.4.is_some())
        );
    }

    /// Run by `walk_under_low_fd_limit` in a child with `ulimit -n 64`.
    #[test]
    #[ignore]
    fn deep_walk_inner() {
        let d = tempfile::tempdir().unwrap();
        // 4 deep chains of 80 levels: holding a descriptor per level would need > 64
        let mut files = 0;
        for c in 0..4 {
            let mut p = d.path().join(format!("c{}", c));
            for i in 0..80 {
                p = p.join(format!("d{}", i));
            }
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("f"), vec![1u8; 64 * 1024]).unwrap();
            files += 1;
        }
        let kb = dir_kb(d.path());
        assert!(kb >= files * 64, "kb={} - subtrees were skipped", kb);
        let mut found = Vec::new();
        let m = Mutex::new(&mut found);
        walk_large(
            d.path(),
            fs::metadata(d.path()).unwrap().dev(),
            60 * 1024,
            &HashSet::new(),
            &|p, _| m.lock().unwrap().push(p),
        );
        assert_eq!(found.len(), files as usize);
    }

    #[test]
    fn walk_under_low_fd_limit() {
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("ulimit -n 64 && exec \"$0\" --exact cleaner::tests::deep_walk_inner --ignored --test-threads=1")
            .arg(exe)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[test]
    fn dir_kb_counts_and_skips_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let big = d.path().join("outside");
        fs::create_dir(&big).unwrap();
        fs::write(big.join("f"), vec![1u8; 1 << 20]).unwrap();
        let root = d.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), vec![1u8; 64 * 1024]).unwrap();
        symlink(&big, root.join("link")).unwrap();
        let kb = dir_kb(&root);
        assert!((64..512).contains(&kb), "kb={}", kb);
    }

    #[test]
    fn plan_skips_protected_careful_and_children() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        fs::create_dir_all(home.join("Library/Caches/x/y")).unwrap();
        fs::create_dir_all(home.join("Documents")).unwrap();
        let ctx = Ctx::new(home.to_str().unwrap());
        let mk = |p: &str, l| Arc::new(Item::new(p, format!("{}/{}", ctx.home, p), l, Mode::Dir));
        let plan = Plan::build(
            &ctx,
            vec![
                mk("Library/Caches/x", Level::Safe),
                mk("Library/Caches/x/y", Level::Safe),
                mk("Documents", Level::Safe),
                mk(".Trash", Level::Safe),
            ],
        );
        assert_eq!(plan.trash.len(), 1);
        assert_eq!(plan.skipped.len(), 2, "{:?}", plan.skipped); // Documents and .Trash: protected
        let plan2 = Plan::build(
            &ctx,
            vec![Arc::new(Item::new(
                "app",
                "/Applications/Falcon.app",
                Level::Careful,
                Mode::Dir,
            ))],
        );
        assert!(plan2.trash.is_empty());
    }

    #[test]
    fn plan_refuses_managed_paths_from_browse() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        let la = home.join("Library/LaunchAgents");
        fs::create_dir_all(&la).unwrap();
        fs::write(la.join("com.zscaler.tray.plist"), "x").unwrap();
        fs::write(la.join("com.example.mine.plist"), "x").unwrap();
        let ctx = Ctx::new(home.to_str().unwrap());
        // Browse gives entries Level::None; list_dir now marks managed ones CAREFUL
        let items = list_dir(&ctx, la.to_str().unwrap(), Level::None, Default::default()).unwrap();
        let z = items
            .iter()
            .find(|i| i.path.ends_with("zscaler.tray.plist"))
            .unwrap();
        assert_eq!(z.level(), Level::Careful);
        // and Plan refuses them even if the level were lost
        let mk = |n: &str| {
            Arc::new(Item::new(
                n,
                la.join(n).to_string_lossy(),
                Level::None,
                Mode::File,
            ))
        };
        let plan = Plan::build(
            &ctx,
            vec![mk("com.zscaler.tray.plist"), mk("com.example.mine.plist")],
        );
        assert_eq!(plan.trash.len(), 1);
        assert!(plan.trash[0].0.path.ends_with("com.example.mine.plist"));
        assert!(
            plan.skipped[0].contains("company-managed"),
            "{:?}",
            plan.skipped
        );
        // a "contents" item never expands into a managed child
        let mut it = Item::new("agents", la.to_string_lossy(), Level::Safe, Mode::Contents);
        it.isdir = true;
        let plan = Plan {
            trash: vec![(Arc::new(it), Eff::Contents)],
            cmds: vec![],
            skipped: vec![],
        };
        let mut errs = vec![];
        let paths = plan.trash_paths(&ctx, &mut errs);
        assert!(paths.iter().all(|p| !p.contains("zscaler")), "{:?}", paths);
    }

    #[test]
    fn known_scan_and_symlink_contents() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        let outside = d.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious"), "keep").unwrap();
        fs::create_dir_all(home.join("Library/Caches/com.foo")).unwrap();
        fs::create_dir_all(home.join(".Trash")).unwrap();
        fs::write(home.join(".Trash/old.txt"), "trashed").unwrap();
        symlink(&outside, home.join("Library/Caches/evil")).unwrap();
        let ctx = Ctx::new(home.to_str().unwrap());
        let list: Shared = Default::default();
        scan_known(&ctx, &list);
        let items = list.lock().unwrap().clone();
        // symlinks in Caches are not listed
        assert!(items.iter().all(|i| !i.path.ends_with("/evil")));
        let trash = items.iter().find(|i| i.path.ends_with("/.Trash")).unwrap();
        assert_eq!(trash.effective(), Eff::Manual);
        // select-all SAFE (the UI's `a`) then plan: Trash never included
        let safe: Vec<_> = items
            .iter()
            .filter(|i| i.level() == Level::Safe && i.effective() != Eff::Manual)
            .cloned()
            .collect();
        let plan = Plan::build(&ctx, safe);
        let mut errs = vec![];
        let paths = plan.trash_paths(&ctx, &mut errs);
        assert!(paths.iter().all(|p| !p.contains("/.Trash")));
        let e = safety::move_to_trash(&ctx, &paths, safety::TrashMode::RenameOnly);
        assert!(e.is_empty(), "{:?}", e);
        assert!(home.join(".Trash/old.txt").exists());
        assert!(outside.join("precious").exists());
        // a contents item whose child is a symlink: link moved, target kept
        let mut it = Item::new(
            "caches",
            home.join("Library/Caches").to_string_lossy(),
            Level::Safe,
            Mode::Contents,
        );
        it.isdir = true;
        let plan = Plan {
            trash: vec![(Arc::new(it), Eff::Contents)],
            cmds: vec![],
            skipped: vec![],
        };
        let paths = plan.trash_paths(&ctx, &mut errs);
        assert!(paths.iter().any(|p| p.ends_with("/evil")));
        assert!(safety::move_to_trash(&ctx, &paths, safety::TrashMode::RenameOnly).is_empty());
        assert!(outside.join("precious").exists());
    }

    #[test]
    fn export_quotes_paths() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        fs::create_dir_all(home.join("Desktop")).unwrap();
        let ctx = Ctx::new(home.to_str().unwrap());
        let it = Arc::new(Item::new(
            "x",
            format!("{}/a\"$(touch pwned)`b`", ctx.home),
            Level::Safe,
            Mode::Dir,
        ));
        let p = export_script(&ctx, &[it]).unwrap();
        let s = fs::read_to_string(p).unwrap();
        assert!(s.contains("# rm -rf '"));
        assert!(
            s.lines()
                .filter(|l| !l.is_empty())
                .all(|l| l.starts_with('#'))
        );
    }

    #[test]
    fn plan_dedupes_nested_and_duplicate_paths() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        fs::create_dir_all(home.join("Library/Caches/a/b")).unwrap();
        fs::create_dir_all(home.join("Library/Caches/c")).unwrap();
        let ctx = Ctx::new(home.to_str().unwrap());
        let mk = |p: &str| {
            Arc::new(Item::new(
                p,
                format!("{}/Library/Caches/{}", ctx.home, p),
                Level::Safe,
                Mode::Dir,
            ))
        };
        let plan = Plan::build(&ctx, vec![mk("a/b"), mk("a"), mk("c"), mk("a"), mk("ab")]);
        let mut got: Vec<&str> = plan.trash.iter().map(|(i, _)| i.label.as_str()).collect();
        got.sort();
        assert_eq!(got, vec!["a", "ab", "c"]); // "ab" is not inside "a"
    }

    #[test]
    fn symlinked_contents_folder_is_skipped_and_walks_cancel() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        let docs = home.join("Documents");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("thesis.txt"), "keep").unwrap();
        fs::create_dir_all(home.join("Library")).unwrap();
        symlink(&docs, home.join("Library/Logs")).unwrap();
        let ctx = Ctx::new(home.to_str().unwrap());
        let mut it = Item::new(
            "logs",
            home.join("Library/Logs").to_string_lossy(),
            Level::Safe,
            Mode::Contents,
        );
        it.isdir = true;
        let plan = Plan {
            trash: vec![(Arc::new(it), Eff::Contents)],
            cmds: vec![],
            skipped: vec![],
        };
        let mut errs = vec![];
        let paths = plan.trash_paths(&ctx, &mut errs);
        assert!(paths.is_empty(), "{:?}", paths);
        assert!(errs[0].contains("symlink"), "{:?}", errs);
        // a cancelled walk reports nothing instead of a partial size
        let stop = AtomicBool::new(true);
        assert_eq!(dir_kb_cancel(&docs, Some(&stop)), None);
        assert!(dir_kb_cancel(&docs, None).unwrap() > 0);
    }
}
