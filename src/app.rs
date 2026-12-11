//! Application state and key handling. Drawing lives in ui.rs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::TableState;

use crate::Args;
use crate::btm::{self, BtmItem};
use crate::cleaner::{self, Eff, Item, Level, Plan, Scanner};
use crate::config;
use crate::dupes;
use crate::ext::{self, ExtItem};
use crate::growth;
use crate::history;
use crate::maint::{self, Checks, Fix, Task};
use crate::managed;
use crate::metrics::{self, Metrics, ProcInfo};
use crate::net;
use crate::runner;
use crate::safety::{self, Ctx};
use crate::startup::{self, Scope, StartupItem};
use crate::uninstall;
use crate::updates;
use crate::util::{self, Cmd, hsize_kb};

pub const TABS: [&str; 6] = [
    "Dashboard",
    "Cleaner",
    "Processes",
    "Startup",
    "Maintenance",
    "Network",
];
pub const T_DASH: usize = 0;
pub const T_CLEAN: usize = 1;
pub const T_PROC: usize = 2;
pub const T_START: usize = 3;
pub const T_MAINT: usize = 4;
pub const T_NET: usize = 5;

pub const SUBS: [&str; 8] = [
    "Candidates",
    "Projects",
    "Large files",
    "Downloads",
    "Apps",
    "Duplicates",
    "History",
    "Browse",
];
pub const APPS: usize = 4;
pub const DUPES: usize = 5;
pub const HISTORY: usize = 6;
pub const BROWSE: usize = 7;
pub const FILTERS: [Option<Level>; 4] = [
    None,
    Some(Level::Safe),
    Some(Level::Review),
    Some(Level::Careful),
];
pub const SORTS: [&str; 4] = ["size", "name", "level", "growth"];

/// Settings (`,`): label, unit, choices. Values outside the choices snap to the nearest.
pub const SETTINGS: [(&str, &str, &[f64]); 4] = [
    (
        "Hide candidates smaller than",
        "MB",
        &[0.0, 10.0, 50.0, 100.0, 250.0, 500.0, 1000.0],
    ),
    (
        "Old / inactive after",
        "days",
        &[30.0, 60.0, 90.0, 180.0, 365.0],
    ),
    (
        "Large file from",
        "MB",
        &[100.0, 250.0, 500.0, 1024.0, 2048.0, 5120.0],
    ),
    (
        "Sample CPU / memory every",
        "s",
        &[0.5, 1.0, 1.5, 2.0, 3.0, 5.0, 10.0],
    ),
];

/// Never signal these: the Mac logs out, hangs or reboots.
const CRITICAL_PROCS: &[&str] = &[
    "kernel_task",
    "launchd",
    "WindowServer",
    "loginwindow",
    "logd",
    "opendirectoryd",
    "securityd",
    "configd",
    "notifyd",
    "diskarbitrationd",
    "coreservicesd",
    "UserEventAgent",
    "syslogd",
    "fseventsd",
    "mds",
    "powerd",
    "distnoted",
    "cfprefsd",
    "trustd",
    "tccd",
    "syspolicyd",
    "endpointsecurityd",
    "sandboxd",
    "kextd",
    "watchdogd",
    "runningboardd",
];

/// Cursor that follows an item (by key) while the list re-sorts underneath it.
#[derive(Default)]
pub struct Pos {
    pub state: TableState,
    pub key: Option<String>,
    /// Key of the row the last frame showed as current: key handlers act on that item even
    /// if the list re-sorted since (sizes being measured, new process samples).
    pub shown: Option<String>,
}

impl Pos {
    pub fn sync(&mut self, keys: &[String]) -> Option<usize> {
        if keys.is_empty() {
            self.state.select(None);
            return None;
        }
        let idx = self
            .key
            .as_ref()
            .and_then(|k| keys.iter().position(|x| x == k))
            .unwrap_or_else(|| self.state.selected().unwrap_or(0).min(keys.len() - 1));
        self.state.select(Some(idx));
        // follow an item only after the user has moved to it; until then stay at the top
        if self.key.is_some() {
            self.key = Some(keys[idx].clone());
        }
        self.shown = Some(keys[idx].clone());
        Some(idx)
    }
    /// For key handling: the row the user saw highlighted, wherever it is now.
    pub fn sync_for_key(&mut self, keys: &[String]) -> Option<usize> {
        if let Some(i) = self
            .shown
            .as_ref()
            .and_then(|k| keys.iter().position(|x| x == k))
        {
            self.state.select(Some(i));
            if self.key.is_some() {
                self.key = Some(keys[i].clone());
            }
            return Some(i);
        }
        self.sync(keys)
    }
    pub fn set(&mut self, idx: isize, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let i = idx.clamp(0, keys.len() as isize - 1) as usize;
        self.state.select(Some(i));
        self.key = Some(keys[i].clone());
    }
}

/// Up/Down/PgUp/PgDn/Home/End/j/k/g/G -> new index.
/// Typed confirmation: exact match, ignoring surrounding spaces.
fn typed_ok(input: &str, phrase: &str) -> bool {
    !phrase.is_empty() && input.trim() == phrase
}

fn nav(code: KeyCode, cur: usize, page: usize) -> Option<isize> {
    let c = cur as isize;
    let p = page.max(1) as isize;
    Some(match code {
        KeyCode::Down | KeyCode::Char('j') => c + 1,
        KeyCode::Up | KeyCode::Char('k') => c - 1,
        KeyCode::PageDown => c + p,
        KeyCode::PageUp => c - p,
        KeyCode::Home | KeyCode::Char('g') => 0,
        KeyCode::End | KeyCode::Char('G') => isize::MAX / 2,
        _ => return None,
    })
}

pub struct BrowseLevel {
    pub path: String,
    /// A list built by the app (Uninstall, orphans) instead of a folder: shown with this
    /// title and each item's `extra` (why it is listed) instead of a size bar.
    pub title: Option<String>,
    pub items: Vec<Arc<Item>>,
    pub pos: Pos,
    /// Set when the level is left: its pending size walks stop.
    pub cancel: Arc<AtomicBool>,
}

impl Drop for BrowseLevel {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub struct CleanerView {
    pub sub: usize,
    pub pos: [Pos; 7],
    /// what mac-doctor moved to the Trash (newest first) with its status, reloaded when stale
    pub history: Vec<(history::Entry, history::Status)>,
    pub history_stale: bool,
    /// `/` text filter for every Cleaner view; `searching` while typing it
    pub search: String,
    pub searching: bool,
    /// `.`: also list what was hidden with `H`
    pub show_hidden: bool,
    /// path -> (KB change, over days) vs the snapshot about a week ago
    pub growth: std::collections::HashMap<String, (i64, i64)>,
    /// today's size snapshot written (once per run, after the first full scan)
    pub growth_saved: bool,
    pub dup: Arc<Mutex<dupes::State>>,
    pub dup_busy: Arc<AtomicBool>,
    pub dup_cancel: Arc<AtomicBool>,
    /// when the Duplicates view was opened (scan starts after a second there)
    pub dup_enter: Option<Instant>,
    /// stopped with Esc: don't start again until `r` or the view is reopened
    pub dup_user_stop: bool,
    /// Browse: draw the folder as a treemap instead of a list
    pub treemap: bool,
    pub stack: Vec<BrowseLevel>,
    pub prev_sub: Option<usize>,
    pub filter: usize,
    pub sort: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProcSort {
    Cpu,
    Mem,
    Pid,
    Name,
}

pub struct NetView {
    pub state: Arc<Mutex<net::NetState>>,
    pub busy: Arc<AtomicBool>,
    pub pos: Pos,
}

pub struct ProcView {
    pub sort: ProcSort,
    pub filter: String,
    pub editing: bool,
    pub mine_only: bool,
    pub pos: Pos,
}

pub const START_FILTERS: [&str; 3] = ["all", "running", "problems"];
pub const START_SUBS: [&str; 3] = ["Launch agents", "Login items", "Extensions"];
pub const S_AGENTS: usize = 0;
pub const S_LOGIN: usize = 1;
pub const S_EXT: usize = 2;

pub struct StartupView {
    pub items: Arc<Mutex<Vec<StartupItem>>>,
    pub loading: Arc<AtomicBool>,
    pub started: bool,
    pub filter: usize,
    pub pos: Pos,
    /// Launch agents / Login items / Extensions
    pub sub: usize,
    /// Err: sfltool missing or its output not understood (view shows why)
    pub login: Arc<Mutex<Result<Vec<BtmItem>, String>>>,
    pub exts: Arc<Mutex<Vec<ExtItem>>>,
    pub pos_l: Pos,
    pub pos_x: Pos,
    /// Extensions: also list macOS's own (read-only)
    pub show_apple: bool,
}

pub const MAINT_SUBS: [&str; 3] = ["Health checks", "Tasks", "Updates"];
pub const M_UPDATES: usize = 2;

pub struct MaintView {
    pub sub: usize,
    pub pos_h: Pos,
    pub pos_t: Pos,
    pub tasks: Vec<Task>,
    pub upd: Arc<Mutex<updates::State>>,
    pub upd_busy: Arc<AtomicBool>,
    pub pos_u: Pos,
}

#[derive(Clone)]
pub enum Then {
    Nothing,
    RescanStartup,
    Recheck,
    Remeasure(Vec<Arc<Item>>),
    /// after an upgrade: list what is still outdated
    Updates,
}

pub enum Action {
    Clean(Plan),
    EmptyTrash,
    Kill {
        pid: u32,
        name: String,
        sig: i32,
        sudo: bool,
        /// `util::proc_ident` when confirmed; the signal is only sent if it still matches.
        ident: Option<String>,
    },
    Run {
        cmds: Vec<Cmd>,
        then: Then,
        how: RunIn,
    },
    RemoveAgent(StartupItem),
    /// Not confirmed actions: slow lookups run after a "Working..." frame.
    Uninstall(String),
    Orphans,
    /// put a history entry back from the Trash
    Restore(history::Entry),
    /// confirmed opt-in: fetch these apps' Sparkle feeds
    CheckSparkle(Vec<(String, String, String, String)>),
    /// write the daily-check LaunchAgent for this executable and load it
    ScheduleCheck(String),
    /// unload the daily-check LaunchAgent and move its plist to the Trash
    UnscheduleCheck,
}

/// Where approved commands run. sudo commands always go to the terminal, whatever this says.
pub enum RunIn {
    /// in the background; errors are flashed (quick launchctl / `open` calls)
    Quiet,
    /// in the app's output view, with this title
    View(String),
    /// TUI suspended, real terminal
    Terminal,
}

pub enum Modal {
    None,
    Confirm {
        title: String,
        lines: Vec<String>,
        action: Action,
        /// Dangerous actions: the user must type this exactly (instead of pressing `y`).
        phrase: Option<String>,
        input: String,
    },
    Info {
        title: String,
        lines: Vec<String>,
    },
    /// Settings (`,`): `vals` are being edited, saved on Enter.
    Settings {
        sel: usize,
        vals: [f64; 4],
    },
    /// Theme picker: moving the cursor applies the theme at once (live preview).
    ThemePick {
        sel: usize,
        original: crate::theme::Theme,
    },
    /// Read-only, scrollable details (e.g. `launchctl print`).
    Detail {
        title: String,
        rows: Vec<crate::startup::DRow>,
        scroll: usize,
    },
    /// Commands running in the app (no terminal): live output, Esc cancels / closes.
    Run(RunView),
}

pub struct RunView {
    pub title: String,
    pub job: Arc<runner::Job>,
    /// first output line shown; ignored while `follow` (stick to the tail)
    pub scroll: usize,
    pub follow: bool,
    /// done once the job finishes (re-measure what was cleaned...)
    pub then: Option<Then>,
}

pub struct App {
    pub args: Args,
    pub ctx: &'static Ctx,
    pub uid: u32,
    pub tab: usize,
    pub metrics: Arc<Mutex<Metrics>>,
    pub scanner: Scanner,
    pub cv: CleanerView,
    pub pv: ProcView,
    pub sv: StartupView,
    pub mv: MaintView,
    pub nv: NetView,
    pub cfg: config::Config,
    pub checks: Checks,
    pub modal: Modal,
    pub flash: Option<(String, Instant)>,
    pub busy: Option<String>,
    pub deferred: Option<Action>,
    pub terminal_request: Option<(Vec<Cmd>, Then)>,
    pub quit: bool,
    pub trashed_kb: u64,
    /// Size of the Trash for the Empty Trash dialog: None = measuring, Some(None) = unknown.
    pub trash_size: Arc<Mutex<Option<Option<u64>>>>,
    /// rows visible in the current list (set while drawing), for PgUp/PgDn
    pub page: usize,
}

impl App {
    pub fn new(args: Args) -> App {
        let ctx = safety::ctx();
        let uid = unsafe { libc::getuid() };
        let metrics = metrics::spawn(std::time::Duration::from_secs_f64(
            args.interval.clamp(0.5, 10.0),
        ));
        let checks = Checks::new();
        checks.refresh(ctx, metrics.clone(), uid);
        let opts = cleaner::Opts {
            days: args.days,
            large_mb: args.large_mb,
            quick: args.quick,
        };
        let cfg = config::load(ctx);
        let clean_filter = cfg.clean_filter.filter(|f| *f < FILTERS.len()).unwrap_or(0);
        let clean_sort = cfg.clean_sort.filter(|s| *s < SORTS.len()).unwrap_or(0);
        let proc_sort = match cfg.proc_sort.as_deref() {
            Some("mem") => ProcSort::Mem,
            Some("pid") => ProcSort::Pid,
            Some("name") => ProcSort::Name,
            _ => ProcSort::Cpu,
        };
        App {
            ctx,
            uid,
            tab: T_DASH,
            scanner: Scanner::new(opts),
            cv: CleanerView {
                sub: 0,
                pos: Default::default(),
                stack: vec![],
                prev_sub: None,
                filter: clean_filter,
                sort: clean_sort,
                dup: Default::default(),
                dup_busy: Default::default(),
                dup_cancel: Default::default(),
                dup_enter: None,
                dup_user_stop: false,
                treemap: false,
                history: Vec::new(),
                history_stale: true,
                search: String::new(),
                searching: false,
                show_hidden: false,
                growth: Default::default(),
                growth_saved: false,
            },
            pv: ProcView {
                sort: proc_sort,
                filter: String::new(),
                editing: false,
                mine_only: false,
                pos: Pos::default(),
            },
            sv: StartupView {
                items: Default::default(),
                loading: Default::default(),
                started: false,
                filter: 0,
                pos: Pos::default(),
                sub: S_AGENTS,
                login: Arc::new(Mutex::new(Ok(Vec::new()))),
                exts: Default::default(),
                pos_l: Pos::default(),
                pos_x: Pos::default(),
                show_apple: false,
            },
            cfg,
            nv: NetView {
                state: Default::default(),
                busy: Default::default(),
                pos: Pos::default(),
            },
            mv: MaintView {
                sub: 0,
                pos_h: Pos::default(),
                pos_t: Pos::default(),
                upd: Default::default(),
                upd_busy: Default::default(),
                pos_u: Pos::default(),
                tasks: maint::tasks(),
            },
            checks,
            metrics,
            modal: Modal::None,
            flash: None,
            busy: None,
            deferred: None,
            terminal_request: None,
            quit: false,
            trashed_kb: 0,
            trash_size: Default::default(),
            page: 10,
            args,
        }
    }

    pub fn flash(&mut self, s: impl Into<String>) {
        self.flash = Some((s.into(), Instant::now()));
    }

    fn confirm(&mut self, title: impl Into<String>, lines: Vec<String>, action: Action) {
        self.modal = Modal::Confirm {
            title: title.into(),
            lines,
            action,
            phrase: None,
            input: String::new(),
        };
    }

    /// Like `confirm`, but the user has to type `phrase` (a label, process name...) to proceed.
    fn confirm_typed(
        &mut self,
        title: impl Into<String>,
        lines: Vec<String>,
        action: Action,
        phrase: impl Into<String>,
    ) {
        self.modal = Modal::Confirm {
            title: title.into(),
            lines,
            action,
            phrase: Some(phrase.into()),
            input: String::new(),
        };
    }

    fn info(&mut self, title: impl Into<String>, lines: Vec<String>) {
        self.modal = Modal::Info {
            title: title.into(),
            lines,
        };
    }

    pub fn metrics(&self) -> Metrics {
        self.metrics.lock().unwrap().clone()
    }

    pub fn set_tab(&mut self, t: usize) {
        self.tab = t;
        // only Dashboard (top processes) and Processes need the per-process list
        metrics::WANT_PROCS.store(matches!(t, T_DASH | T_PROC), Ordering::Relaxed);
        match t {
            T_CLEAN => self.scanner.start(self.ctx),
            T_START if !self.sv.started => self.rescan_startup(),
            T_NET => {
                // re-check when the last look is a minute old
                let stale = self
                    .nv
                    .state
                    .lock()
                    .unwrap()
                    .updated
                    .is_none_or(|t| t.elapsed().as_secs() > 60);
                if stale {
                    net::refresh(self.nv.state.clone(), self.nv.busy.clone());
                }
            }
            _ => {}
        }
    }

    pub fn rescan_startup(&mut self) {
        self.sv.started = true;
        if self.sv.loading.swap(true, Ordering::SeqCst) {
            return;
        }
        let (items, login, exts, loading, ctx, uid) = (
            self.sv.items.clone(),
            self.sv.login.clone(),
            self.sv.exts.clone(),
            self.sv.loading.clone(),
            self.ctx,
            self.uid,
        );
        std::thread::spawn(move || {
            let _done = util::ClearOnDrop(loading); // also if the scan panics
            let r = startup::scan(ctx, uid);
            *items.lock().unwrap() = r;
            let l = btm::scan(uid);
            *login.lock().unwrap() = l;
            let x = ext::scan();
            *exts.lock().unwrap() = x;
        });
    }

    // ------------------------------------------------------------ cleaner data

    /// Hidden with `H`: the path itself or a folder above it.
    pub fn is_hidden(&self, path: &str) -> bool {
        self.cfg.hidden.iter().any(|h| {
            path == h
                || path
                    .strip_prefix(h.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        })
    }

    fn save_cfg(&mut self) {
        if let Err(e) = config::save(self.ctx, &self.cfg) {
            self.flash(format!("Settings not saved: {}", e));
        }
    }

    /// `H`: hide / unhide the current item (in Duplicates: the group's folder when the
    /// group sits in one folder, e.g. a game's data).
    fn toggle_hidden(&mut self, it: &Item) {
        let covering: Vec<String> = self
            .cfg
            .hidden
            .iter()
            .filter(|h| {
                it.path == **h
                    || it
                        .path
                        .strip_prefix(h.as_str())
                        .is_some_and(|r| r.starts_with('/'))
            })
            .cloned()
            .collect();
        if !covering.is_empty() {
            for h in &covering {
                self.cfg.hidden.remove(h);
            }
            self.save_cfg();
            self.flash(format!(
                "Unhidden: {}",
                covering
                    .iter()
                    .map(|h| self.ctx.tilde(h))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            return;
        }
        let target = if self.cv.sub == DUPES {
            let d = self.cv.dup.lock().unwrap();
            let folder = d
                .group_of_path(&it.path)
                .map(|g| dupes::common_dir(&d.groups[g].paths));
            let home = std::path::Path::new(&self.ctx.home);
            match folder {
                Some(f)
                    if std::path::Path::new(&f)
                        .strip_prefix(home)
                        .is_ok_and(|r| r.components().count() >= 2) =>
                {
                    f
                }
                _ => it.path.clone(),
            }
        } else {
            it.path.clone()
        };
        self.cfg.hidden.insert(target.clone());
        self.save_cfg();
        self.flash(format!(
            "Hidden {} from the lists (. shows hidden, H there unhides).",
            self.ctx.tilde(&target)
        ));
    }

    /// After the first full scan of a run: store today's sizes, compare with a week ago.
    fn tick_growth(&mut self) {
        if self.cv.growth_saved
            || !self.scanner.started
            || !self.scanner.is_done()
            || cleaner::PENDING.load(Ordering::Relaxed) > 0
        {
            return;
        }
        self.cv.growth_saved = true;
        let lists = self.scanner.lists();
        let mut sizes = std::collections::HashMap::new();
        for l in [lists[0], lists[1]] {
            for it in l.lock().unwrap().iter().filter(|i| !i.gone()) {
                if let Some(kb) = it.kb() {
                    sizes.insert(it.path.clone(), kb);
                }
            }
        }
        let day = growth::today();
        let _ = growth::record(self.ctx, day, sizes.clone());
        let snaps = growth::load(self.ctx);
        if let Some(base) = growth::baseline(&snaps, day) {
            self.cv.growth = growth::diff(base, day, &sizes)
                .into_iter()
                .filter(|(_, (d, _))| d.abs() >= growth::MIN_SHOWN_KB)
                .collect();
        }
    }

    /// `,`: edit the remembered settings.
    fn open_settings(&mut self) {
        let a = &self.args;
        self.modal = Modal::Settings {
            sel: 0,
            vals: [
                a.min_mb as f64,
                a.days as f64,
                a.large_mb as f64,
                a.interval,
            ],
        };
    }

    fn key_settings(&mut self, k: KeyEvent, mut sel: usize, mut vals: [f64; 4]) {
        let step = |v: f64, choices: &[f64], up: bool| -> f64 {
            if up {
                choices.iter().copied().find(|c| *c > v + 1e-9).unwrap_or(v)
            } else {
                choices
                    .iter()
                    .rev()
                    .copied()
                    .find(|c| *c < v - 1e-9)
                    .unwrap_or(v)
            }
        };
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.flash("Settings not changed.");
                return;
            }
            KeyCode::Enter => {
                let [min_mb, days, large_mb, interval] = vals;
                self.args.min_mb = min_mb as u64;
                self.args.days = days as u64;
                self.args.large_mb = large_mb as u64;
                self.cfg.min_mb = Some(min_mb as u64);
                self.cfg.days = Some(days as u64);
                self.cfg.large_mb = Some(large_mb as u64);
                self.cfg.interval = Some(interval);
                self.save_cfg();
                self.flash(
                    "Saved. The size filter applies now; days, large files and sampling on the next start.",
                );
                return;
            }
            KeyCode::Up | KeyCode::Char('k') => sel = (sel + SETTINGS.len() - 1) % SETTINGS.len(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => sel = (sel + 1) % SETTINGS.len(),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('+') | KeyCode::Char('=') => {
                vals[sel] = step(vals[sel], SETTINGS[sel].2, true)
            }
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('-') => {
                vals[sel] = step(vals[sel], SETTINGS[sel].2, false)
            }
            _ => {}
        }
        self.modal = Modal::Settings { sel, vals };
    }

    /// `/` filter: every word of the search appears in the label or path (any case).
    pub fn matches(&self, label: &str, path: &str) -> bool {
        if self.cv.search.is_empty() {
            return true;
        }
        let hay = format!("{} {}", label, path).to_lowercase();
        self.cv
            .search
            .to_lowercase()
            .split_whitespace()
            .all(|w| hay.contains(w))
    }

    pub fn history_visible(&self) -> Vec<(history::Entry, history::Status)> {
        self.cv
            .history
            .iter()
            .filter(|(e, _)| self.matches(&e.source, &e.path))
            .cloned()
            .collect()
    }

    fn refresh_history(&mut self) {
        let ctx = self.ctx;
        self.cv.history = history::load(ctx)
            .into_iter()
            .map(|e| {
                let st = history::status(ctx, &e);
                (e, st)
            })
            .collect();
        self.cv.history_stale = false;
    }

    fn key_search(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Enter => self.cv.searching = false,
            KeyCode::Esc => {
                self.cv.searching = false;
                self.cv.search.clear();
            }
            KeyCode::Backspace => {
                self.cv.search.pop();
            }
            KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cv.search.clear()
            }
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cv.search.push(c)
            }
            _ => {}
        }
    }

    fn key_history(&mut self, k: KeyEvent) {
        let vis = self.history_visible();
        let keys: Vec<String> = vis
            .iter()
            .map(|(e, _)| format!("{}:{}", e.time, e.path))
            .collect();
        let cur_idx = self.cv.pos[HISTORY].sync_for_key(&keys);
        let cur = cur_idx.map(|i| vis[i].clone());
        if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), self.page) {
            self.cv.pos[HISTORY].set(n, &keys);
            return;
        }
        match k.code {
            KeyCode::Char('r') => {
                self.refresh_history();
                self.flash("History refreshed.");
            }
            KeyCode::Char('o') => {
                let Some((e, st)) = cur else { return };
                let target = match st {
                    history::Status::InTrash => history::locate(self.ctx, &e, false),
                    history::Status::Back => Some(e.path.clone()),
                    _ => None,
                };
                match target {
                    Some(t) => {
                        let _ = std::process::Command::new("open")
                            .arg("-R")
                            .arg(&t)
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                    None => {
                        let _ = std::process::Command::new("open")
                            .arg(&self.ctx.trash)
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                }
            }
            KeyCode::Char('u') | KeyCode::Enter => {
                let Some((e, st)) = cur else { return };
                match st {
                    history::Status::Summary => {
                        self.flash("That was a folder's contents: put items back from the Trash in Finder (o).");
                        return;
                    }
                    history::Status::Back => {
                        self.flash("It is already back in place.");
                        return;
                    }
                    _ => {}
                }
                let from = match (&e.trash, st) {
                    (Some(t), history::Status::InTrash) => format!("   from the Trash: {}", t),
                    _ => "   looking for it in the Trash through Finder (its name there is not known)".into(),
                };
                self.confirm(
                    "Put back from the Trash?",
                    vec![
                        format!("Move it back to {}", self.ctx.tilde(&e.path)),
                        from,
                        String::new(),
                        "Nothing is replaced: if something is at that path now, it is not moved."
                            .into(),
                    ],
                    Action::Restore(e),
                );
            }
            _ => {}
        }
    }

    pub fn clean_visible(&self) -> Vec<Arc<Item>> {
        if self.cv.sub == DUPES {
            // group order (most wasted first), kept copy first in each group: no sorting;
            // a group is hidden when any of its copies is
            let lvl = FILTERS[self.cv.filter];
            let d = self.cv.dup.lock().unwrap();
            let hidden_groups: std::collections::HashSet<usize> = d
                .items
                .iter()
                .zip(&d.group_of)
                .filter(|(it, _)| self.is_hidden(&it.path))
                .map(|(_, g)| *g)
                .collect();
            return d
                .items
                .iter()
                .zip(&d.group_of)
                .filter(|(it, g)| {
                    !it.gone()
                        && lvl.is_none_or(|l| it.level() == l)
                        && self.matches(&it.label, &it.path)
                        && (self.cv.show_hidden || !hidden_groups.contains(*g))
                })
                .map(|(it, _)| it.clone())
                .collect();
        }
        let (items, minkb): (Vec<Arc<Item>>, u64) = if self.cv.sub == BROWSE {
            (
                self.cv
                    .stack
                    .last()
                    .map(|b| b.items.clone())
                    .unwrap_or_default(),
                0,
            )
        } else {
            // History has its own list (history_visible); only scanner views index lists()
            let Some(list) = self
                .scanner
                .lists()
                .get(self.cv.sub)
                .map(|l| l.lock().unwrap().clone())
            else {
                return Vec::new();
            };
            let minkb = match self.cv.sub {
                0 => self.args.min_mb * 1024,
                1 => 10 * 1024,
                _ => 0,
            };
            (list, minkb)
        };
        let lvl = FILTERS[self.cv.filter];
        let mut out: Vec<Arc<Item>> = items
            .into_iter()
            .filter(|it| {
                !it.gone()
                    && it.kb().is_none_or(|k| k >= minkb)
                    && lvl.is_none_or(|l| it.level() == l)
                    && self.matches(&it.label, &it.path)
                    && (self.cv.show_hidden || !self.is_hidden(&it.path))
            })
            .collect();
        // Sizes and levels are atomics that scanner threads update during the sort; a key that
        // changes mid-sort makes Rust's sort panic. sort_by_cached_key reads each key once.
        match SORTS[self.cv.sort] {
            "size" => out
                .sort_by_cached_key(|i| std::cmp::Reverse(i.kb().map(|k| k as i128).unwrap_or(-1))),
            "name" => out.sort_by_cached_key(|i| i.label.to_lowercase()),
            "growth" => out.sort_by_cached_key(|i| {
                (
                    std::cmp::Reverse(self.cv.growth.get(&i.path).map(|g| g.0).unwrap_or(i64::MIN)),
                    std::cmp::Reverse(i.kb().unwrap_or(0)),
                )
            }),
            _ => out.sort_by_cached_key(|i| (i.level(), std::cmp::Reverse(i.kb().unwrap_or(0)))),
        }
        out
    }

    fn all_items(&self) -> Vec<Arc<Item>> {
        let mut v = Vec::new();
        for l in self.scanner.lists() {
            v.extend(l.lock().unwrap().iter().cloned());
        }
        for b in &self.cv.stack {
            v.extend(b.items.iter().cloned());
        }
        v.extend(self.cv.dup.lock().unwrap().items.iter().cloned());
        v
    }

    pub fn selected_items(&self) -> Vec<Arc<Item>> {
        let mut seen = std::collections::HashSet::new();
        self.all_items()
            .into_iter()
            .filter(|it| it.selected() && !it.gone() && seen.insert(it.path.clone()))
            .collect()
    }

    pub fn clean_pos(&mut self) -> &mut Pos {
        if self.cv.sub == BROWSE {
            &mut self.cv.stack.last_mut().expect("browse stack").pos
        } else {
            &mut self.cv.pos[self.cv.sub]
        }
    }

    fn after_change(&self, path: &str, removed: bool) {
        let p = vec![path.to_string()];
        if removed {
            self.after_changes(&p, &[]);
        } else {
            self.after_changes(&[], &p);
        }
    }

    /// `removed` paths are gone (their items and everything below are hidden); `changed`
    /// paths and every ancestor of either are re-measured, each distinct path once.
    fn after_changes(&self, removed: &[String], changed: &[String]) {
        use std::collections::{HashMap, HashSet};
        use std::path::Path;
        let removed_set: HashSet<&str> = removed.iter().map(|s| s.as_str()).collect();
        let mut remeasure: HashSet<&str> = changed.iter().map(|s| s.as_str()).collect();
        for p in removed.iter().chain(changed) {
            let mut cur = Path::new(p.as_str()).parent();
            while let Some(a) = cur.and_then(|a| a.to_str()) {
                if !remeasure.insert(a) {
                    break; // its ancestors are in already
                }
                cur = Path::new(a).parent();
            }
        }
        let is_removed = |p: &str| {
            let mut cur = Some(Path::new(p));
            while let Some(a) = cur {
                if a.to_str().is_some_and(|s| removed_set.contains(s)) {
                    return true;
                }
                cur = a.parent();
            }
            false
        };
        let mut groups: HashMap<String, Vec<Arc<Item>>> = HashMap::new();
        for it in self.all_items() {
            if !removed_set.is_empty() && is_removed(&it.path) {
                it.set_gone(true);
                it.set_selected(false);
            } else if remeasure.contains(it.path.as_str()) {
                groups.entry(it.path.clone()).or_default().push(it);
            }
        }
        for (_, g) in groups {
            cleaner::measure_group(g, None);
        }
    }

    // ------------------------------------------------------------ process data

    pub fn proc_visible(&self, m: &Metrics) -> Vec<ProcInfo> {
        let f = self.pv.filter.to_lowercase();
        let mut v: Vec<ProcInfo> = m
            .procs
            .iter()
            .filter(|p| !self.pv.mine_only || p.uid == self.uid)
            .filter(|p| {
                f.is_empty()
                    || p.name.to_lowercase().contains(&f)
                    || p.cmd.to_lowercase().contains(&f)
                    || p.pid.to_string() == f
            })
            .cloned()
            .collect();
        match self.pv.sort {
            ProcSort::Cpu => v.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(b.mem.cmp(&a.mem))),
            ProcSort::Mem => v.sort_by_key(|p| std::cmp::Reverse(p.mem)),
            ProcSort::Pid => v.sort_by_key(|p| p.pid),
            ProcSort::Name => v.sort_by_key(|p| p.name.to_lowercase()),
        }
        v
    }

    pub fn login_visible(&self) -> Vec<BtmItem> {
        self.sv.login.lock().unwrap().clone().unwrap_or_default()
    }

    pub fn ext_visible(&self) -> Vec<ExtItem> {
        let v = self.sv.exts.lock().unwrap().clone();
        v.into_iter()
            .filter(|e| self.sv.show_apple || !e.apple())
            .collect()
    }

    pub fn startup_visible(&self) -> Vec<StartupItem> {
        let items = self.sv.items.lock().unwrap().clone();
        items
            .into_iter()
            .filter(|i| match self.sv.filter {
                1 => i.pid.is_some(),
                2 => i.orphaned(),
                _ => true,
            })
            .collect()
    }

    // ------------------------------------------------------------ keys

    pub fn on_key(&mut self, k: KeyEvent) {
        // modal first
        match std::mem::replace(&mut self.modal, Modal::None) {
            Modal::Confirm {
                title,
                lines,
                action,
                phrase: Some(phrase),
                mut input,
            } => {
                match k.code {
                    KeyCode::Esc => {
                        self.flash("Cancelled.");
                        return;
                    }
                    KeyCode::Enter if typed_ok(&input, &phrase) => {
                        self.busy = Some("Working...".into());
                        self.deferred = Some(action);
                        return;
                    }
                    KeyCode::Enter => {
                        self.flash(format!(
                            "Type `{}` exactly to confirm, or Esc to cancel.",
                            phrase
                        ));
                    }
                    KeyCode::Backspace => {
                        input.pop();
                    }
                    KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        input.clear()
                    }
                    KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                        input.push(c)
                    }
                    _ => {}
                }
                self.modal = Modal::Confirm {
                    title,
                    lines,
                    action,
                    phrase: Some(phrase),
                    input,
                };
                return;
            }
            Modal::Confirm {
                title,
                lines,
                action,
                phrase: None,
                input,
            } => {
                if matches!(k.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                    self.busy = Some("Working...".into());
                    self.deferred = Some(action);
                } else if matches!(k.code, KeyCode::Up | KeyCode::Down) {
                    self.modal = Modal::Confirm {
                        title,
                        lines,
                        action,
                        phrase: None,
                        input,
                    };
                } else {
                    self.flash("Cancelled.");
                }
                return;
            }
            Modal::Info { .. } => return,
            Modal::Settings { sel, vals } => {
                self.key_settings(k, sel, vals);
                return;
            }
            Modal::Run(mut rv) => {
                let done = rv.job.is_done();
                let ctrl_c =
                    k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c');
                match k.code {
                    _ if ctrl_c && !done => rv.job.cancel(),
                    KeyCode::Esc | KeyCode::Char('x') if !done => rv.job.cancel(),
                    _ if done
                        && (ctrl_c
                            || matches!(
                                k.code,
                                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')
                            )) =>
                    {
                        // runs `then` here only if tick() hasn't yet
                        if let Some(t) = rv.then.take() {
                            self.after(t);
                        }
                        return;
                    }
                    KeyCode::End | KeyCode::Char('G') => rv.follow = true,
                    code => {
                        let page = self.page.max(1);
                        let code = if code == KeyCode::Char(' ') {
                            KeyCode::PageDown
                        } else {
                            code
                        };
                        if let Some(n) = nav(code, rv.scroll, page) {
                            // ui clamps the upper end and turns follow back on at the bottom
                            rv.scroll = n.max(0) as usize;
                            rv.follow = false;
                        }
                    }
                }
                self.modal = Modal::Run(rv);
                return;
            }
            Modal::ThemePick { sel, original } => {
                use crate::theme::{self, ALL};
                let n = ALL.len();
                let sel = match k.code {
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        let t = ALL[sel];
                        theme::set(t);
                        match theme::save(self.ctx, t) {
                            Ok(()) => self.flash(format!("Theme: {} (saved)", t.name())),
                            Err(e) => self.flash(format!("Theme: {} (not saved: {})", t.name(), e)),
                        }
                        return;
                    }
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('t') => {
                        theme::set(original);
                        return;
                    }
                    KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => (sel + 1) % n,
                    KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => (sel + n - 1) % n,
                    KeyCode::Home | KeyCode::Char('g') => 0,
                    KeyCode::End | KeyCode::Char('G') => n - 1,
                    KeyCode::Char(c @ '1'..='9') => (c as usize - '1' as usize).min(n - 1),
                    _ => sel,
                };
                theme::set(ALL[sel]);
                self.modal = Modal::ThemePick { sel, original };
                return;
            }
            Modal::Detail {
                title,
                rows,
                scroll,
            } => {
                let page = self.page.max(1);
                let scroll = match k.code {
                    KeyCode::Esc
                    | KeyCode::Enter
                    | KeyCode::Left
                    | KeyCode::Backspace
                    | KeyCode::Char('q')
                    | KeyCode::Char('h') => return,
                    KeyCode::Char(' ') => scroll + page,
                    code => match nav(code, scroll, page) {
                        Some(n) => n.max(0) as usize, // ui clamps the upper end
                        None => scroll,
                    },
                };
                self.modal = Modal::Detail {
                    title,
                    rows,
                    scroll,
                };
                return;
            }
            Modal::None => {}
        }
        if self.cv.searching && self.tab == T_CLEAN {
            self.key_search(k);
            return;
        }
        if self.pv.editing && self.tab == T_PROC {
            match k.code {
                KeyCode::Enter | KeyCode::Esc => self.pv.editing = false,
                KeyCode::Backspace => {
                    self.pv.filter.pop();
                }
                KeyCode::Char(c) => self.pv.filter.push(c),
                _ => {}
            }
            self.pv.pos.key = None;
            return;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        match k.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => self.quit = true,
            KeyCode::Char(c @ '1'..='6') => self.set_tab(c as usize - '1' as usize),
            KeyCode::Tab => self.set_tab((self.tab + 1) % TABS.len()),
            KeyCode::BackTab => self.set_tab((self.tab + TABS.len() - 1) % TABS.len()),
            KeyCode::Char('?') => self.help(),
            KeyCode::Char('T') => self.ask_empty_trash(),
            KeyCode::Char('t') => self.pick_theme(),
            KeyCode::Char(',') => self.open_settings(),
            _ => match self.tab {
                T_DASH => self.key_dash(k),
                T_CLEAN => self.key_clean(k),
                T_PROC => self.key_proc(k),
                T_START => self.key_start(k),
                T_NET => self.key_net(k),
                T_MAINT => self.key_maint(k),
                _ => {}
            },
        }
    }

    fn key_dash(&mut self, k: KeyEvent) {
        if k.code == KeyCode::Char('r') {
            self.checks
                .refresh(self.ctx, self.metrics.clone(), self.uid);
            self.flash("Re-running health checks...");
        }
    }

    fn key_clean(&mut self, k: KeyEvent) {
        let view_key = matches!(
            k.code,
            KeyCode::Char('[') | KeyCode::Char(']') | KeyCode::Left | KeyCode::Right
        );
        match k.code {
            KeyCode::Char('/') => {
                self.cv.searching = true;
                return;
            }
            KeyCode::Esc if !self.cv.search.is_empty() => {
                self.cv.search.clear();
                return;
            }
            _ if self.cv.sub == HISTORY && !view_key && k.code != KeyCode::Char('b') => {
                self.key_history(k);
                return;
            }
            _ => {}
        }
        let vis = self.clean_visible();
        let keys: Vec<String> = vis.iter().map(|i| i.path.clone()).collect();
        if self.cv.sub == BROWSE && self.cv.stack.is_empty() {
            self.cv.sub = 0;
        }
        let cur_idx = self.clean_pos().sync_for_key(&keys);
        let cur = cur_idx.map(|i| vis[i].clone());
        let page = self.page;
        if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), page) {
            self.clean_pos().set(n, &keys);
            return;
        }
        match k.code {
            // Left/Right switch views like [ ]; inside Browse they stay folder open/back.
            KeyCode::Char('[') | KeyCode::Char(']') | KeyCode::Left | KeyCode::Right
                if self.cv.sub != BROWSE
                    || matches!(k.code, KeyCode::Char('[') | KeyCode::Char(']')) =>
            {
                let n = SUBS.len() as isize;
                let d = if matches!(k.code, KeyCode::Char(']') | KeyCode::Right) {
                    1
                } else {
                    -1
                };
                let mut s = (self.cv.sub as isize + d).rem_euclid(n) as usize;
                if s == BROWSE && self.cv.stack.is_empty() {
                    s = (s as isize + d).rem_euclid(n) as usize;
                }
                self.cv.sub = s;
                self.cv.prev_sub = None;
            }
            KeyCode::Char('b') => {
                if self.cv.stack.is_empty() {
                    let home = self.ctx.home.clone();
                    self.open_dir(&home, Level::None);
                    self.cv.prev_sub = None;
                } else {
                    self.cv.sub = BROWSE;
                }
            }
            KeyCode::Char(' ') => {
                if let Some(it) = cur {
                    if it.mode == cleaner::Mode::Manual {
                        self.flash(format!(
                            "Manual item: {}",
                            it.cmd.clone().unwrap_or_default()
                        ));
                    } else if it.level() == Level::Careful || managed::is_managed_path(&it.path) {
                        self.flash(format!("CAREFUL item - remove it yourself: {}", it.note));
                    } else {
                        it.set_selected(!it.selected());
                        let i = cur_idx.unwrap_or(0) as isize + 1;
                        self.clean_pos().set(i, &keys);
                    }
                }
            }
            KeyCode::Char('a') => {
                let mut c = 0;
                for it in &vis {
                    if it.level() == Level::Safe
                        && !matches!(it.effective(), Eff::Manual | Eff::Missing)
                    {
                        it.set_selected(true);
                        c += 1;
                    }
                }
                self.flash(format!("Selected {} SAFE item(s) in this view.", c));
            }
            KeyCode::Char('n') => {
                for it in self.all_items() {
                    it.set_selected(false);
                }
            }
            KeyCode::Enter if self.cv.sub == APPS => {
                if let Some(it) = cur {
                    self.busy = Some("Looking for the app's files...".into());
                    self.deferred = Some(Action::Uninstall(it.path.clone()));
                }
            }
            KeyCode::Char('r') if self.cv.sub == DUPES => {
                if self.cv.dup_busy.load(Ordering::Relaxed) {
                    self.flash("Already looking for duplicates... (Esc stops)");
                } else {
                    self.cv.dup_user_stop = false;
                    self.start_dupes();
                }
            }
            KeyCode::Esc if self.cv.sub == DUPES && self.cv.dup_busy.load(Ordering::Relaxed) => {
                self.cv.dup_cancel.store(true, Ordering::SeqCst);
                self.cv.dup_user_stop = true;
                self.flash("Stopped looking for duplicates. r starts again.");
            }
            KeyCode::Char('K') if self.cv.sub == DUPES => {
                let kept = cur.filter(|it| self.cv.dup.lock().unwrap().keep(&it.path));
                if let Some(it) = kept {
                    self.flash(format!(
                        "Keeping {} in its group.",
                        self.ctx.tilde(&it.path)
                    ));
                }
            }
            KeyCode::Char('v') if self.cv.sub == BROWSE => {
                self.cv.treemap = !self.cv.treemap;
            }
            KeyCode::Char('L') if self.cv.sub == APPS => {
                self.busy = Some("Looking for leftovers of removed apps...".into());
                self.deferred = Some(Action::Orphans);
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(it) = cur {
                    if it.isdir {
                        self.open_dir(&it.path.clone(), it.level());
                    } else {
                        self.flash(it.describe(self.ctx));
                    }
                }
            }
            KeyCode::Left | KeyCode::Backspace | KeyCode::Esc | KeyCode::Char('h') => {
                self.go_back()
            }
            KeyCode::Char('d') | KeyCode::Delete => self.ask_clean(cur),
            KeyCode::Char('o') => {
                if let Some(it) = cur {
                    let _ = std::process::Command::new("open")
                        .arg("-R")
                        .arg(&it.path)
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
            KeyCode::Char('f') => {
                self.cv.filter = (self.cv.filter + 1) % FILTERS.len();
                self.cfg.clean_filter = Some(self.cv.filter);
                self.save_cfg();
            }
            KeyCode::Char('s') => {
                self.cv.sort = (self.cv.sort + 1) % SORTS.len();
                self.cfg.clean_sort = Some(self.cv.sort);
                self.save_cfg();
            }
            KeyCode::Char('H') => {
                if let Some(it) = cur {
                    self.toggle_hidden(&it);
                }
            }
            KeyCode::Char('.') => {
                self.cv.show_hidden = !self.cv.show_hidden;
                self.flash(if self.cv.show_hidden {
                    "Showing hidden items too (H unhides)."
                } else {
                    "Hidden items are hidden again."
                });
            }
            KeyCode::Char('r') => {
                if let Some(it) = cur {
                    cleaner::measure(&it);
                }
            }
            KeyCode::Char('e') => {
                let sel = self.selected_items();
                if sel.is_empty() {
                    self.flash("Select items first (Space).");
                } else {
                    match cleaner::export_script(self.ctx, &sel) {
                        Ok(p) => self.flash(format!("Exported to {}", self.ctx.tilde(&p))),
                        Err(e) => self.flash(format!("Export failed: {}", e)),
                    }
                }
            }
            _ => {}
        }
    }

    fn open_dir(&mut self, path: &str, level: Level) {
        let cancel = Arc::new(AtomicBool::new(false));
        match cleaner::list_dir(self.ctx, path, level, cancel.clone()) {
            Ok(items) => {
                if self.cv.sub != BROWSE {
                    self.cv.prev_sub = Some(self.cv.sub);
                    self.cv.stack.clear();
                    self.cv.sub = BROWSE;
                }
                self.cv.stack.push(BrowseLevel {
                    path: path.to_string(),
                    title: None,
                    items,
                    pos: Pos::default(),
                    cancel,
                });
            }
            Err(e) => self.flash(e),
        }
    }

    fn go_back(&mut self) {
        if self.cv.sub != BROWSE {
            return;
        }
        if self.cv.stack.len() > 1 {
            self.cv.stack.pop();
        } else if let Some(p) = self.cv.prev_sub.take() {
            self.cv.sub = p;
        } else if let Some(top) = self.cv.stack.last()
            && top.path != "/"
        {
            let parent = std::path::Path::new(&top.path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or("/".into());
            self.cv.stack.clear();
            self.cv.sub = 0;
            self.open_dir(&parent, Level::None);
            self.cv.prev_sub = None;
        }
    }

    fn ask_clean(&mut self, cur: Option<Arc<Item>>) {
        let mut targets = self.selected_items();
        if targets.is_empty() {
            targets.extend(cur);
        }
        if targets.is_empty() {
            return;
        }
        // duplicates: only while the group's kept copy is still there, unchanged in size
        let mut dup_skipped = Vec::new();
        {
            let d = self.cv.dup.lock().unwrap();
            targets.retain(|t| {
                let Some(g) = d.group_of_path(&t.path) else {
                    return true;
                };
                let ok = d.kept(g).is_some_and(|k| {
                    k.path != t.path
                        && std::fs::symlink_metadata(&k.path)
                            .is_ok_and(|m| m.is_file() && m.len() == d.groups[g].size)
                });
                if !ok {
                    dup_skipped.push(self.ctx.tilde(&t.path));
                }
                ok
            });
        }
        if !dup_skipped.is_empty() && targets.is_empty() {
            self.flash(format!(
                "Not removed - the copy kept in their group changed or is gone (press r to scan again): {}",
                dup_skipped.join(", ")
            ));
            return;
        }
        let plan = Plan::build(self.ctx, targets);
        if plan.is_empty() {
            self.flash(format!("Nothing to do. {}", plan.skipped.join("; ")));
            return;
        }
        let n = plan.trash.len() + plan.cmds.len();
        let lines = plan.lines(self.ctx);
        // an application goes too: type its name, like other hard-to-undo actions
        let app = plan
            .trash
            .iter()
            .find(|(i, _)| i.path.ends_with(".app"))
            .and_then(|(i, _)| {
                std::path::Path::new(&i.path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
            });
        match app {
            Some(name) => self.confirm_typed(
                format!("Clean {} item(s), including an app?", n),
                lines,
                Action::Clean(plan),
                name,
            ),
            None => self.confirm(format!("Clean {} item(s)?", n), lines, Action::Clean(plan)),
        }
    }

    /// Show a list the app built (Uninstall, orphans) as a Browse level; sizes are measured
    /// in the background and stop when the level is left.
    fn open_list(&mut self, path: &str, title: String, items: Vec<cleaner::Item>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let items: Vec<Arc<Item>> = items.into_iter().map(Arc::new).collect();
        for it in &items {
            cleaner::measure_group(vec![it.clone()], Some(cancel.clone()));
        }
        if self.cv.sub != BROWSE {
            self.cv.prev_sub = Some(self.cv.sub);
            self.cv.stack.clear();
            self.cv.sub = BROWSE;
        }
        self.cv.stack.push(BrowseLevel {
            path: path.to_string(),
            title: Some(title),
            items,
            pos: Pos::default(),
            cancel,
        });
    }

    fn ask_empty_trash(&mut self) {
        // Measuring a big Trash takes seconds: do it on a plain thread and let the dialog
        // show the size when it arrives (ui reads `trash_size`), instead of freezing here.
        *self.trash_size.lock().unwrap() = None;
        let (out, ctx) = (self.trash_size.clone(), self.ctx);
        std::thread::spawn(move || {
            let kb = maint::trash_kb(ctx);
            *out.lock().unwrap() = Some(kb);
        });
        self.confirm_typed(
            "Empty Trash?",
            vec![
                "Permanently delete everything in the Trash.".into(),
                "This cannot be undone.".into(),
            ],
            Action::EmptyTrash,
            "empty trash",
        );
    }

    fn key_proc(&mut self, k: KeyEvent) {
        let m = self.metrics();
        let vis = self.proc_visible(&m);
        let keys: Vec<String> = vis.iter().map(|p| p.pid.to_string()).collect();
        let cur_idx = self.pv.pos.sync_for_key(&keys);
        let cur = cur_idx.map(|i| vis[i].clone());
        if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), self.page) {
            self.pv.pos.set(n, &keys);
            return;
        }
        match k.code {
            KeyCode::Char(c @ ('c' | 'm' | 'p' | 'n')) => {
                self.pv.sort = match c {
                    'm' => ProcSort::Mem,
                    'p' => ProcSort::Pid,
                    'n' => ProcSort::Name,
                    _ => ProcSort::Cpu,
                };
                self.cfg.proc_sort = Some(
                    match c {
                        'm' => "mem",
                        'p' => "pid",
                        'n' => "name",
                        _ => "cpu",
                    }
                    .into(),
                );
                self.save_cfg();
            }
            KeyCode::Char('u') => self.pv.mine_only = !self.pv.mine_only,
            KeyCode::Char('/') => {
                self.pv.editing = true;
                self.pv.filter.clear();
            }
            KeyCode::Esc => self.pv.filter.clear(),
            KeyCode::Char('o') => {
                if let Some(p) = cur.filter(|p| !p.exe.is_empty()) {
                    let _ = std::process::Command::new("open")
                        .arg("-R")
                        .arg(&p.exe)
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
            KeyCode::Char('x') | KeyCode::Char('K') => {
                let Some(p) = cur else { return };
                self.ask_kill(p, k.code == KeyCode::Char('K'));
            }
            _ => {}
        }
    }

    /// Quit (SIGTERM) or force-kill (SIGKILL) a process, after the refusal checks and a
    /// confirm. Used by Processes and by Network's listening ports.
    fn ask_kill(&mut self, p: ProcInfo, force: bool) {
        if let Some(why) = self.kill_refusal(&p) {
            self.flash(why);
            return;
        }
        let sudo = p.uid != self.uid;
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        let mut lines = vec![
            format!(
                "{} {} (pid {}, user {})",
                if force { "Force kill" } else { "Quit" },
                p.name,
                p.pid,
                p.user
            ),
            format!("Command: {}", p.cmd.chars().take(90).collect::<String>()),
        ];
        if p.mem > 0 {
            lines.push(format!(
                "CPU {:.1}%   Memory {}",
                p.cpu,
                util::hbytes(p.mem)
            ));
        }
        lines.push(String::new());
        if force {
            lines.push("SIGKILL: unsaved work in this process is lost.".into());
        } else {
            lines.push("SIGTERM: asks the process to quit cleanly.".into());
        }
        if sudo {
            lines.push(format!(
                "Owned by {} - runs `sudo kill` in the terminal.",
                p.user
            ));
        }
        let title = format!(
            "{} process {}?",
            if force { "Force kill" } else { "Quit" },
            p.pid
        );
        let action = Action::Kill {
            pid: p.pid,
            name: p.name.clone(),
            sig,
            sudo,
            ident: util::proc_ident(p.pid),
        };
        if force || sudo {
            self.confirm_typed(title, lines, action, p.name.clone());
        } else {
            self.confirm(title, lines, action);
        }
    }

    fn key_net(&mut self, k: KeyEvent) {
        let ports = self.nv.state.lock().unwrap().ports.clone();
        let keys: Vec<String> = ports
            .iter()
            .map(|l| format!("{}:{}", l.pid, l.port))
            .collect();
        let cur_idx = self.nv.pos.sync_for_key(&keys);
        let cur = cur_idx.map(|i| ports[i].clone());
        if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), self.page) {
            self.nv.pos.set(n, &keys);
            return;
        }
        match k.code {
            KeyCode::Char('r') => {
                net::refresh(self.nv.state.clone(), self.nv.busy.clone());
                self.flash("Checking the network...");
            }
            KeyCode::Char('n') => self.run_in_app(
                "Network quality (networkQuality)",
                vec![Cmd::new(
                    "Measure speed and responsiveness (~20 s, uses data)",
                    &["/usr/bin/networkQuality"],
                    false,
                )],
                Then::Nothing,
            ),
            KeyCode::Char('o') | KeyCode::Char('x') | KeyCode::Char('K') => {
                let Some(l) = cur else { return };
                let exe = util::output(&["/bin/ps", "-o", "comm=", "-p", &l.pid.to_string()])
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if exe.is_empty() {
                    self.flash(format!("{} (pid {}) is gone - press r.", l.cmd, l.pid));
                    return;
                }
                if k.code == KeyCode::Char('o') {
                    let _ = std::process::Command::new("open")
                        .arg("-R")
                        .arg(&exe)
                        .stderr(std::process::Stdio::null())
                        .status();
                    return;
                }
                let p = ProcInfo {
                    pid: l.pid,
                    uid: l.uid,
                    user: l.user.clone(),
                    name: l.cmd.clone(),
                    cmd: exe.clone(),
                    exe,
                    ..Default::default()
                };
                self.ask_kill(p, k.code == KeyCode::Char('K'));
            }
            _ => {}
        }
    }

    fn kill_refusal(&self, p: &ProcInfo) -> Option<String> {
        if p.pid <= 1 || p.pid == std::process::id() {
            return Some("Refusing to signal this process.".into());
        }
        if CRITICAL_PROCS.contains(&p.name.as_str()) {
            return Some(format!(
                "{} is a core macOS process - quitting it can log you out or hang the Mac.",
                p.name
            ));
        }
        if managed::is_managed_process(&p.name, &p.exe) {
            return Some(format!(
                "{} looks like company-managed security software - not touched here.",
                p.name
            ));
        }
        None
    }

    fn key_start(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Char('[') | KeyCode::Char(']') => {
                let n = START_SUBS.len();
                self.sv.sub = if k.code == KeyCode::Char(']') {
                    (self.sv.sub + 1) % n
                } else {
                    (self.sv.sub + n - 1) % n
                };
                return;
            }
            KeyCode::Char('r') => {
                self.rescan_startup();
                return;
            }
            _ => {}
        }
        match self.sv.sub {
            S_LOGIN => self.key_login(k),
            S_EXT => self.key_ext(k),
            _ => self.key_agents(k),
        }
    }

    fn key_login(&mut self, k: KeyEvent) {
        let vis = self.login_visible();
        let keys: Vec<String> = vis.iter().map(|i| i.identifier.clone()).collect();
        let cur_idx = self.sv.pos_l.sync_for_key(&keys);
        let cur = cur_idx.map(|i| vis[i].clone());
        if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), self.page) {
            self.sv.pos_l.set(n, &keys);
            return;
        }
        match k.code {
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                let Some(it) = cur else { return };
                self.modal = Modal::Detail {
                    title: it.name.clone(),
                    rows: it.details(),
                    scroll: 0,
                };
            }
            KeyCode::Char('o') => {
                let _ = std::process::Command::new("open")
                    .arg(btm::SETTINGS_URL)
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            KeyCode::Char(' ') | KeyCode::Char('e') => {
                let Some(it) = cur else { return };
                self.flash(if it.managed {
                    "Company-managed / security software - not changeable here."
                } else if it.legacy() {
                    "Legacy agent: turn it off in the Launch agents view ([), or in System Settings (o)."
                } else {
                    "macOS has no command for this: press o for System Settings > Login Items."
                });
            }
            _ => {}
        }
    }

    fn key_ext(&mut self, k: KeyEvent) {
        let vis = self.ext_visible();
        let keys: Vec<String> = vis
            .iter()
            .map(|i| format!("{}{}", if i.system { "sys:" } else { "" }, i.id))
            .collect();
        let cur_idx = self.sv.pos_x.sync_for_key(&keys);
        let cur = cur_idx.map(|i| vis[i].clone());
        if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), self.page) {
            self.sv.pos_x.set(n, &keys);
            return;
        }
        match k.code {
            KeyCode::Char('a') => {
                self.sv.show_apple = !self.sv.show_apple;
                self.flash(if self.sv.show_apple {
                    "Showing macOS's own extensions too (read-only)."
                } else {
                    "Hiding macOS's own extensions."
                });
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                let Some(it) = cur else { return };
                self.modal = Modal::Detail {
                    title: it.name.clone(),
                    rows: it.details(),
                    scroll: 0,
                };
            }
            KeyCode::Char('o') => {
                if let Some(it) = cur.filter(|i| !i.path.is_empty()) {
                    let _ = std::process::Command::new("open")
                        .arg("-R")
                        .arg(&it.path)
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
            KeyCode::Char(' ') | KeyCode::Char('e') => {
                let Some(it) = cur else { return };
                if let Some(why) = it.refusal() {
                    self.flash(why);
                    return;
                }
                let cmd = it.toggle_cmd();
                let verb = if it.enabled() { "Turn off" } else { "Turn on" };
                let mut lines = vec![
                    format!("{} {} ({})", verb, it.name, it.kind()),
                    format!(
                        "From: {}",
                        if it.parent.is_empty() {
                            "?"
                        } else {
                            &it.parent
                        }
                    ),
                    String::new(),
                    "Command:".into(),
                    format!("   $ {}", cmd.display()),
                    String::new(),
                    "Reversible: press Space again to undo.".into(),
                ];
                if it.enabled() {
                    lines.push("The app keeps working; only this extension stops.".into());
                }
                self.confirm(
                    format!("{} extension?", verb),
                    lines,
                    Action::Run {
                        cmds: vec![cmd],
                        then: Then::RescanStartup,
                        how: RunIn::Quiet,
                    },
                );
            }
            _ => {}
        }
    }

    fn key_agents(&mut self, k: KeyEvent) {
        let vis = self.startup_visible();
        let keys: Vec<String> = vis.iter().map(|i| i.plist.clone()).collect();
        let cur_idx = self.sv.pos.sync_for_key(&keys);
        let cur = cur_idx.map(|i| vis[i].clone());
        if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), self.page) {
            self.sv.pos.set(n, &keys);
            return;
        }
        match k.code {
            KeyCode::Char('f') => self.sv.filter = (self.sv.filter + 1) % START_FILTERS.len(),
            KeyCode::Char('o') => {
                if let Some(it) = cur {
                    let _ = std::process::Command::new("open")
                        .arg("-R")
                        .arg(&it.plist)
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                let Some(it) = cur else { return };
                self.modal = Modal::Detail {
                    title: it.label.clone(),
                    rows: it.details(self.uid),
                    scroll: 0,
                };
            }
            KeyCode::Char(' ') | KeyCode::Char('e') => {
                let Some(it) = cur else { return };
                if let Some(why) = startup_refusal(&it) {
                    self.flash(why);
                    return;
                }
                let cmds = it.toggle_cmds(self.uid);
                let verb = if it.disabled { "Enable" } else { "Disable" };
                let mut lines = vec![
                    format!("{} {} ({})", verb, it.label, it.scope.as_str()),
                    format!(
                        "Program: {}",
                        if it.program.is_empty() {
                            "?"
                        } else {
                            &it.program
                        }
                    ),
                    String::new(),
                    "Commands:".into(),
                ];
                lines.extend(cmds.iter().map(|c| format!("   $ {}", c.display())));
                lines.push(String::new());
                lines.push("Reversible: select it again to undo.".into());
                if it.needs_sudo() {
                    lines.push("System daemon: runs with sudo in the terminal.".into());
                }
                let how = if it.needs_sudo() {
                    RunIn::Terminal
                } else {
                    RunIn::Quiet
                };
                self.confirm_typed(
                    format!("{} startup item?", verb),
                    lines,
                    Action::Run {
                        cmds,
                        then: Then::RescanStartup,
                        how,
                    },
                    it.label.clone(),
                );
            }
            KeyCode::Char('d') => {
                let Some(it) = cur else { return };
                if let Some(why) = startup_refusal(&it) {
                    self.flash(why);
                    return;
                }
                if it.scope != Scope::User {
                    self.flash("Only your own agents (~/Library/LaunchAgents) can be removed here. Disable this one instead (Space).");
                    return;
                }
                if !self.ctx.can_trash(&it.plist) {
                    self.flash("Protected location.");
                    return;
                }
                let lines = vec![
                    format!("Stop {} and move its plist to the Trash:", it.label),
                    format!("   {}", self.ctx.tilde(&it.plist)),
                    String::new(),
                    "Undo: Put Back from the Trash, then log out and in.".into(),
                ];
                let label = it.label.clone();
                self.confirm_typed(
                    "Remove startup item?",
                    lines,
                    Action::RemoveAgent(it),
                    label,
                );
            }
            _ => {}
        }
    }

    fn ask_schedule(&mut self) {
        let plist = maint::check_plist_path(self.ctx);
        let target = format!("gui/{}/{}", self.uid, maint::CHECK_LABEL);
        if safety::lexists(&plist) {
            self.confirm(
                "Turn off the daily check?",
                vec![
                    "Stop the daily health check notification:".into(),
                    format!("   $ launchctl bootout {}", target),
                    format!("   move {} to the Trash", self.ctx.tilde(&plist)),
                ],
                Action::UnscheduleCheck,
            );
            return;
        }
        let exe = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if exe.is_empty() {
            self.flash("Can't tell where this program is.");
            return;
        }
        let mut lines = vec![
            format!(
                "Every day at {}:00, run the health checks and show a notification",
                maint::CHECK_HOUR
            ),
            "when something is WARN or FAIL (a missed run happens on wake).".into(),
            String::new(),
            format!("Creates {}", self.ctx.tilde(&plist)),
            format!("   runs: {} --check", exe),
            format!(
                "   $ launchctl bootstrap gui/{} {}",
                self.uid,
                self.ctx.tilde(&plist)
            ),
            String::new(),
            "Undo: run this task again (or remove it in Startup).".into(),
        ];
        if exe.contains("/target/") || exe.contains("/.claude/worktrees/") {
            lines.push(
                "! This is a build output: if it is rebuilt elsewhere or deleted, the check stops."
                    .into(),
            );
        }
        self.confirm(
            "Turn on the daily check?",
            lines,
            Action::ScheduleCheck(exe),
        );
    }

    /// brew / mas again (local), and the Sparkle feeds again if they were checked before.
    fn check_updates(&mut self) {
        updates::check_local(self.mv.upd.clone(), self.mv.upd_busy.clone());
        if self.mv.upd.lock().unwrap().sparkle_done {
            let apps = updates::sparkle_apps(self.ctx);
            updates::check_sparkle(self.mv.upd.clone(), apps);
        }
    }

    fn key_updates(&mut self, k: KeyEvent) {
        let items = self.mv.upd.lock().unwrap().items.clone();
        let keys: Vec<String> = items.iter().map(|u| u.key()).collect();
        let cur_idx = self.mv.pos_u.sync_for_key(&keys);
        let cur = cur_idx.map(|i| items[i].clone());
        if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), self.page) {
            self.mv.pos_u.set(n, &keys);
            return;
        }
        match k.code {
            KeyCode::Char('r') => {
                self.check_updates();
                self.flash("Checking for updates...");
            }
            KeyCode::Char('s') => {
                let apps = updates::sparkle_apps(self.ctx);
                if apps.is_empty() {
                    self.flash("No app in /Applications declares a Sparkle feed (SUFeedURL).");
                    return;
                }
                let mut hosts: Vec<&str> = apps.iter().map(|a| updates::host(&a.3)).collect();
                hosts.sort();
                hosts.dedup();
                let mut lines = vec![
                    format!(
                        "Download the update feeds of {} app(s) to compare versions.",
                        apps.len()
                    ),
                    "Nothing is installed. This contacts each developer's server:".into(),
                ];
                lines.extend(hosts.iter().take(12).map(|h| format!("   {}", h)));
                if hosts.len() > 12 {
                    lines.push(format!("   ... and {} more", hosts.len() - 12));
                }
                self.confirm("Check app feeds online?", lines, Action::CheckSparkle(apps));
            }
            KeyCode::Char('o') => {
                if let Some(updates::Source::Sparkle(path)) = cur.map(|u| u.source) {
                    let _ = std::process::Command::new("open")
                        .arg(&path)
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let Some(u) = cur else { return };
                let Some(cmd) = u.cmd() else {
                    self.flash(if u.pinned {
                        format!(
                            "{} is pinned in Homebrew: `brew unpin {}` first.",
                            u.name, u.name
                        )
                    } else {
                        format!(
                            "{} updates itself: open it (o) and use its Check for Updates.",
                            u.name
                        )
                    });
                    return;
                };
                if !cmd.available() {
                    self.flash(format!("`{}` is not installed.", cmd.argv[0]));
                    return;
                }
                let lines = vec![
                    format!(
                        "{}: {} -> {} ({})",
                        u.name,
                        u.installed,
                        u.latest,
                        u.source.as_str()
                    ),
                    String::new(),
                    "Command (output shown here):".into(),
                    format!("   $ {}", cmd.display()),
                    String::new(),
                    "Quit the app first if it is running.".into(),
                ];
                self.confirm(
                    format!("Update {}?", u.name),
                    lines,
                    Action::Run {
                        cmds: vec![cmd],
                        then: Then::Updates,
                        how: RunIn::View(format!("Update {}", u.name)),
                    },
                );
            }
            _ => {}
        }
    }

    fn key_maint(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Char('[') | KeyCode::Char(']') | KeyCode::Left | KeyCode::Right => {
                let n = MAINT_SUBS.len();
                self.mv.sub = if matches!(k.code, KeyCode::Char(']') | KeyCode::Right) {
                    (self.mv.sub + 1) % n
                } else {
                    (self.mv.sub + n - 1) % n
                };
                if self.mv.sub == M_UPDATES {
                    let first = {
                        let s = self.mv.upd.lock().unwrap();
                        !s.local_done && !s.sparkle_running
                    };
                    if first && !self.mv.upd_busy.load(Ordering::Relaxed) {
                        updates::check_local(self.mv.upd.clone(), self.mv.upd_busy.clone());
                        if self.args.check_updates {
                            let apps = updates::sparkle_apps(self.ctx);
                            updates::check_sparkle(self.mv.upd.clone(), apps);
                        }
                    }
                }
                return;
            }
            _ if self.mv.sub == M_UPDATES => {
                self.key_updates(k);
                return;
            }
            KeyCode::Char('r') => {
                self.checks
                    .refresh(self.ctx, self.metrics.clone(), self.uid);
                self.flash("Re-running health checks...");
                return;
            }
            _ => {}
        }
        if self.mv.sub == 0 {
            let list = self.checks.list.lock().unwrap().clone();
            let keys: Vec<String> = list.iter().map(|c| c.name.to_string()).collect();
            let cur_idx = self.mv.pos_h.sync_for_key(&keys);
            if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), self.page) {
                self.mv.pos_h.set(n, &keys);
                return;
            }
            if k.code == KeyCode::Enter {
                let Some(c) = cur_idx.map(|i| list[i].clone()) else {
                    return;
                };
                match c.fix {
                    Fix::None => self.flash("No automatic fix for this one."),
                    Fix::Goto(t, _) => self.set_tab(t),
                    Fix::EmptyTrash => self.ask_empty_trash(),
                    Fix::Cmds(cmds) => {
                        let mut lines = vec![
                            format!("{}: {}", c.name, c.detail),
                            String::new(),
                            "Commands:".into(),
                        ];
                        lines.extend(cmds.iter().map(|c| format!("   $ {}", c.display())));
                        let terminal = cmds.iter().any(|c| c.sudo);
                        let title = format!("Fix: {}?", c.name);
                        let action = Action::Run {
                            cmds,
                            then: Then::Recheck,
                            how: if terminal {
                                RunIn::Terminal
                            } else {
                                RunIn::Quiet
                            },
                        };
                        if terminal {
                            self.confirm_typed(title, lines, action, c.name);
                        } else {
                            self.confirm(title, lines, action);
                        }
                    }
                }
            }
        } else if self.mv.sub == 1 {
            let keys: Vec<String> = self.mv.tasks.iter().map(|t| t.name.to_string()).collect();
            let cur_idx = self.mv.pos_t.sync_for_key(&keys);
            if let Some(n) = nav(k.code, cur_idx.unwrap_or(0), self.page) {
                self.mv.pos_t.set(n, &keys);
                return;
            }
            if k.code == KeyCode::Enter {
                let Some(t) = cur_idx.map(|i| self.mv.tasks[i].clone()) else {
                    return;
                };
                if t.name == maint::SCHEDULE_TASK {
                    self.ask_schedule();
                    return;
                }
                if !t.available() {
                    let missing: Vec<_> = t
                        .cmds
                        .iter()
                        .filter(|c| !c.available())
                        .map(|c| c.argv[0].clone())
                        .collect();
                    self.flash(format!(
                        "Not available: {} not installed.",
                        missing.join(", ")
                    ));
                    return;
                }
                let sudo = t.needs_sudo();
                let mut lines = vec![
                    t.desc.to_string(),
                    String::new(),
                    if sudo {
                        "Commands (run in the terminal):".into()
                    } else {
                        "Commands (output shown here):".into()
                    },
                ];
                lines.extend(t.cmds.iter().map(|c| format!("   $ {}", c.display())));
                if sudo {
                    lines.push(String::new());
                    lines.push("sudo will ask for your password.".into());
                }
                let title = format!("Run: {}?", t.name);
                let action = Action::Run {
                    cmds: t.cmds,
                    then: Then::Recheck,
                    how: if sudo {
                        RunIn::Terminal
                    } else {
                        RunIn::View(t.name.to_string())
                    },
                };
                if sudo {
                    self.confirm_typed(title, lines, action, t.name);
                } else {
                    self.confirm(title, lines, action);
                }
            }
        }
    }

    fn pick_theme(&mut self) {
        let cur = crate::theme::current();
        self.modal = Modal::ThemePick {
            sel: crate::theme::ALL
                .iter()
                .position(|t| *t == cur)
                .unwrap_or(0),
            original: cur,
        };
    }

    fn help(&mut self) {
        let mut lines: Vec<String> = vec![
            "Global:  1-6 / Tab  switch tab   t  theme   ,  settings   ?  help   T  empty Trash   q  quit".into(),
            String::new(),
        ];
        let tab: &[&str] = match self.tab {
            T_DASH => &[
                "Dashboard:",
                "  Live CPU, memory, network, disk, battery and a health summary.",
                "  r  re-run health checks",
            ],
            T_CLEAN => &[
                "Cleaner:",
                "  [ ] or Left/Right  switch view (Candidates, Projects, Large, Downloads, Apps, Browse)",
                "  Up/Down j/k  move        Space  select        a  select all SAFE in view",
                "  Enter  open folder   Esc/Bksp  back   (in Browse: Right open, Left back)   n  clear",
                "  Apps: Enter  uninstall (app + its files)   L  leftovers of removed apps",
                "  Duplicates: starts after a second in the view and reads files 1 MB+ in Downloads, Documents,",
                "    Desktop, Movies, Music, Pictures. Esc or leaving the view stops it; r scans again.",
                "    a  select every extra copy   K  keep this copy instead (one per group is always kept)",
                "  Browse: v  treemap / list",
                "  History: what mac-doctor moved to the Trash.  u/Enter  put back (asks first)  o  show in Finder",
                "  /  search in any view (words, any case)   Esc  clear the search",
                "  H  hide this item for good (Duplicates: its group's folder)   .  show hidden",
                "  s  sort size / name / level / growth (vs a snapshot about a week old)",
                "  d  clean selected (moves to Trash, confirm first)   b  browse home",
                "  o  reveal in Finder   f  filter level   s  sort   r  re-measure   e  export script",
                "",
                "  Cleaning moves files to the Trash (Put Back works). Space is freed after T.",
                "  SAFE regenerates on its own; REVIEW check first; CAREFUL is personal data.",
            ],
            T_PROC => &[
                "Processes:",
                "  c/m/p/n  sort by CPU / memory / pid / name     u  only my processes",
                "  /  filter (Enter to finish, Esc clears)          o  reveal executable",
                "  x  quit process (SIGTERM)    K  force kill (SIGKILL)",
                "  Other users' processes use sudo. Core macOS and security agents are refused.",
            ],
            T_START => &[
                "Startup:   [ ]  switch view (Launch agents, Login items, Extensions)   r  rescan",
                "  Launch agents (launchd):",
                "    Enter  details (launchctl print)   Space  disable/enable (reversible)   d  remove own agent",
                "    f  filter all/running/problems   o  reveal plist",
                "  Login items (Background Task Management, read-only):",
                "    Enter  details   o  open System Settings > Login Items (macOS has no command to toggle them)",
                "  Extensions (pluginkit / system extensions):",
                "    Enter  details   Space  turn off/on (pluginkit -e ignore|use)   a  show macOS's own   o  reveal",
                "  ORPHAN = the program it starts no longer exists (app was deleted).",
                "  Company-managed security agents can't be changed here.",
            ],
            T_NET => &[
                "Network:",
                "  Connection, Wi-Fi and checks (ping gateway + 1.1.1.1, DNS lookups) refresh on r",
                "  Listening ports: TCP ports your processes accept connections on.",
                "    PUBLIC = bound to all interfaces (reachable from the network, firewall permitting)",
                "  Up/Down  move   x  quit process   K  force kill   o  reveal program",
                "  n  network quality test (networkQuality, ~20 s, shown in the app)",
            ],
            _ => &[
                "Maintenance:",
                "  [ ] or Left/Right  switch Health checks / Tasks / Updates",
                "  Enter  apply the suggested fix / run the task (confirm first)",
                "  r  re-run health checks",
                "  Tasks show their output in the app; sudo tasks run in the terminal so sudo can ask for your password.",
                "  Updates: Homebrew (and App Store via `mas`) - checked locally, no network.",
                "    Enter  update (brew upgrade / mas upgrade, confirm first)   r  re-check",
                "    s  also check apps' own update feeds (Sparkle) online - asks first, lists the servers",
                "    --check-updates  do that automatically",
            ],
        };
        lines.extend(tab.iter().map(|s| s.to_string()));
        if self.tab == T_DASH {
            let live = crate::events::live_summary();
            lines.push(format!(
                "  Event-driven (no polling): {}. Sampled every --interval: CPU, memory, network, disk.",
                if live.is_empty() { "none" } else { &live }
            ));
        }
        self.info("Help", lines);
    }

    // ------------------------------------------------------------ actions

    /// History's FROM column: the item's name, or the view it came from when the name is
    /// just its path (duplicates, uninstall leftovers, Browse entries).
    fn source_of(&self, it: &Item) -> String {
        if !it.label.starts_with('~') && !it.label.starts_with('/') && !it.label.contains('/') {
            return it.label.clone();
        }
        if self
            .cv
            .dup
            .lock()
            .unwrap()
            .group_of_path(&it.path)
            .is_some()
        {
            return "Duplicates".into();
        }
        if self.cv.sub == BROWSE
            && let Some(t) = self.cv.stack.last().and_then(|b| b.title.clone())
        {
            return t;
        }
        SUBS.get(self.cv.sub).unwrap_or(&"Cleaner").to_string()
    }

    /// Move one file to the Trash and log it in the history.
    fn trash_one(&mut self, path: &str, source: &str) -> Vec<String> {
        let kb = std::fs::symlink_metadata(path)
            .map(|m| m.len() / 1024)
            .unwrap_or(0);
        let logged = [(path.to_string(), (kb, source.to_string()))].into();
        self.cv.history_stale = true;
        history::trash(
            self.ctx,
            &[path.to_string()],
            safety::trash_mode(),
            &logged,
            vec![],
        )
    }

    /// Runs an approved action (called by the main loop after a "Working..." frame).
    pub fn execute(&mut self, action: Action) {
        match action {
            Action::Clean(plan) => {
                let mut errors = Vec::new();
                let tkb = plan.trash_kb(); // before re-measuring resets sizes
                if !plan.trash.is_empty() {
                    let paths = plan.trash_paths(self.ctx, &mut errors);
                    // History: one line per item; a folder's contents as one summary line
                    let now = util::now_secs();
                    let mut logged = std::collections::HashMap::new();
                    let mut summaries = Vec::new();
                    for (it, m) in &plan.trash {
                        let kb = it.kb().unwrap_or(0);
                        let source = self.source_of(it);
                        if *m == Eff::Contents {
                            summaries.push(history::Entry {
                                time: now,
                                path: format!("{}/*", it.path.trim_end_matches('/')),
                                kb,
                                source,
                                trash: None,
                            });
                        } else {
                            logged.insert(it.path.clone(), (kb, source));
                        }
                    }
                    errors.extend(history::trash(
                        self.ctx,
                        &paths,
                        safety::trash_mode(),
                        &logged,
                        summaries,
                    ));
                    self.cv.history_stale = true;
                    // one pass for the whole plan: hide what is gone, re-measure each
                    // affected folder (and the Trash) once
                    let removed: Vec<String> =
                        paths.into_iter().filter(|p| !safety::lexists(p)).collect();
                    let mut changed: Vec<String> = plan
                        .trash
                        .iter()
                        .filter(|(_, m)| *m == Eff::Contents)
                        .map(|(it, _)| it.path.clone())
                        .collect();
                    changed.push(self.ctx.trash.clone());
                    self.after_changes(&removed, &changed);
                    self.trashed_kb += tkb;
                } else {
                    self.after_change(&self.ctx.trash.clone(), false);
                }
                for it in self.all_items() {
                    it.set_selected(false);
                }
                if !plan.cmds.is_empty() {
                    let cmds: Vec<Cmd> = plan
                        .cmds
                        .iter()
                        .map(|i| Cmd::sh(&i.label, i.cmd.as_deref().unwrap_or("true"), false))
                        .collect();
                    let then = Then::Remeasure(plan.cmds.clone());
                    // interactive tools (pickers, prompts) need the real terminal
                    if plan
                        .cmds
                        .iter()
                        .any(|i| cleaner::needs_tty(i.cmd.as_deref().unwrap_or("")))
                    {
                        self.terminal_request = Some((cmds, then));
                    } else {
                        self.run_in_app("Cleanup commands", cmds, then);
                    }
                }
                if let Some(e) = errors.first() {
                    self.flash(format!("Done with {} error(s): {}", errors.len(), e));
                } else if !plan.trash.is_empty() {
                    self.flash(format!(
                        "Done. Moved {} to Trash - press T to empty it and free the space.",
                        hsize_kb(Some(tkb))
                    ));
                }
            }
            Action::EmptyTrash => {
                let (ok, out) = util::output_all(&[
                    "osascript".into(),
                    "-e".into(),
                    safety::EMPTY_TRASH.into(),
                ]);
                self.after_change(&self.ctx.trash.clone(), false);
                self.flash(if ok {
                    "Trash emptied.".to_string()
                } else {
                    format!("Finder error: {}", out.trim())
                });
                self.checks
                    .refresh(self.ctx, self.metrics.clone(), self.uid);
            }
            Action::Kill {
                pid,
                name,
                sig,
                sudo,
                ident,
            } => {
                // the user may have taken a while to type the name: if the pid now belongs
                // to another process (exited + reused), don't signal it
                if ident.is_none() || util::proc_ident(pid) != ident {
                    self.flash(format!(
                        "{} (pid {}) is no longer the same process - nothing sent.",
                        name, pid
                    ));
                    return;
                }
                if sudo {
                    let s = if sig == libc::SIGKILL {
                        "-KILL"
                    } else {
                        "-TERM"
                    };
                    self.terminal_request = Some((
                        vec![Cmd::new(
                            &format!("Signal {}", name),
                            &["kill", s, &pid.to_string()],
                            true,
                        )],
                        Then::Nothing,
                    ));
                } else {
                    let r = unsafe { libc::kill(pid as i32, sig) };
                    if r == 0 {
                        self.flash(format!(
                            "Sent {} to {} ({}).",
                            if sig == libc::SIGKILL {
                                "SIGKILL"
                            } else {
                                "SIGTERM"
                            },
                            name,
                            pid
                        ));
                    } else {
                        self.flash(format!(
                            "kill {} failed: {}",
                            pid,
                            std::io::Error::last_os_error()
                        ));
                    }
                }
            }
            Action::Run { cmds, then, how } => {
                if matches!(how, RunIn::Terminal) || cmds.iter().any(|c| c.sudo) {
                    self.terminal_request = Some((cmds, then));
                } else if let RunIn::View(title) = how {
                    self.run_in_app(&title, cmds, then);
                } else {
                    let mut errs = Vec::new();
                    for c in &cmds {
                        let (ok, out) = util::output_all(&c.argv);
                        if !ok {
                            errs.push(format!("{}: {}", c.label, util::oneline(out.trim())));
                        }
                    }
                    if errs.is_empty() {
                        self.flash("Done.");
                    } else {
                        self.flash(errs.join("; "));
                    }
                    self.after(then);
                }
            }
            Action::Uninstall(path) => {
                let app = uninstall::AppInfo::read(&path);
                let installed = uninstall::installed_ids(self.ctx);
                let items =
                    uninstall::find(self.ctx, &app, &installed, &uninstall::running_paths());
                let n = items.len() - 1;
                let blocked = items[0].level() == Level::Careful;
                self.open_list(&path, format!("Uninstall {}", app.name), items);
                self.flash(if blocked {
                    format!("{}: the app itself can't be removed here - see its row.", app.name)
                } else {
                    format!(
                        "{} related item(s). a selects the app + exact bundle-id matches, d moves them to the Trash.",
                        n
                    )
                });
            }
            Action::ScheduleCheck(exe) => {
                let plist = maint::check_plist_path(self.ctx);
                if let Some(dir) = std::path::Path::new(&plist).parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if let Err(e) = maint::check_plist(&exe).to_file_xml(&plist) {
                    self.flash(format!("Could not write {}: {}", self.ctx.tilde(&plist), e));
                    return;
                }
                let (ok, out) = util::output_all(&[
                    "launchctl".into(),
                    "bootstrap".into(),
                    format!("gui/{}", self.uid),
                    plist.clone(),
                ]);
                self.flash(if ok {
                    format!(
                        "Daily check on: every day at {}:00 (Startup tab shows {}).",
                        maint::CHECK_HOUR,
                        maint::CHECK_LABEL
                    )
                } else {
                    format!(
                        "Wrote the agent; it loads at next login ({})",
                        util::oneline(out.trim())
                    )
                });
                if self.sv.started {
                    self.rescan_startup();
                }
            }
            Action::UnscheduleCheck => {
                let plist = maint::check_plist_path(self.ctx);
                let _ = util::output_all(&[
                    "launchctl".into(),
                    "bootout".into(),
                    format!("gui/{}/{}", self.uid, maint::CHECK_LABEL),
                ]);
                let errs = self.trash_one(&plist, "daily check agent");
                self.flash(match errs.first() {
                    None => "Daily check off (its plist is in the Trash).".to_string(),
                    Some(e) => format!("Could not remove it: {}", e),
                });
                if self.sv.started {
                    self.rescan_startup();
                }
            }
            Action::CheckSparkle(apps) => {
                let n = apps.len();
                updates::check_sparkle(self.mv.upd.clone(), apps);
                self.flash(format!("Checking {} app feed(s)...", n));
            }
            Action::Restore(e) => {
                match history::restore(self.ctx, &e, true) {
                    Ok(msg) => {
                        for it in self.all_items() {
                            if it.path == e.path {
                                it.set_gone(false);
                            }
                        }
                        self.after_change(&self.ctx.trash.clone(), false);
                        self.flash(msg);
                    }
                    Err(err) => self.flash(format!("Not put back: {}", err)),
                }
                self.refresh_history();
            }
            Action::Orphans => {
                let installed = uninstall::installed_ids(self.ctx);
                let items = uninstall::orphans(self.ctx, &installed);
                let n = items.len();
                let lib = self.ctx.lib("");
                self.open_list(&lib, "Leftovers of removed apps".into(), items);
                self.flash(format!(
                    "{} folder(s) named after apps that are not installed. All REVIEW: check each one (CLI tools land here too).",
                    n
                ));
            }
            Action::RemoveAgent(it) => {
                let target = format!("gui/{}/{}", self.uid, it.label);
                let _ = util::output_all(&["launchctl".into(), "bootout".into(), target]);
                let errs = self.trash_one(&it.plist, &it.label);
                if errs.is_empty() {
                    self.flash(format!("Removed {} (plist is in the Trash).", it.label));
                } else {
                    self.flash(errs.join("; "));
                }
                self.rescan_startup();
            }
        }
    }

    /// Run non-sudo commands in the background and show their output in a view.
    pub fn run_in_app(&mut self, title: &str, cmds: Vec<Cmd>, then: Then) {
        if cmds.iter().any(|c| c.sudo) {
            // sudo must prompt in the real terminal
            self.terminal_request = Some((cmds, then));
            return;
        }
        self.modal = Modal::Run(RunView {
            title: title.into(),
            job: runner::spawn(cmds),
            scroll: 0,
            follow: true,
            then: Some(then),
        });
    }

    fn start_dupes(&mut self) {
        dupes::scan(
            self.ctx,
            self.cv.dup.clone(),
            self.cv.dup_busy.clone(),
            self.cv.dup_cancel.clone(),
        );
    }

    /// Duplicates: start after a second in the view (paging past it with [ ] doesn't read
    /// any file), stop when the view is left.
    fn tick_dupes(&mut self) {
        let busy = self.cv.dup_busy.load(Ordering::Relaxed);
        if self.tab == T_CLEAN && self.cv.sub == DUPES {
            let since = *self.cv.dup_enter.get_or_insert_with(Instant::now);
            let done = self.cv.dup.lock().unwrap().done;
            if !done && !busy && !self.cv.dup_user_stop && since.elapsed().as_millis() >= 1000 {
                self.start_dupes();
            }
        } else {
            self.cv.dup_enter = None;
            self.cv.dup_user_stop = false;
            if busy {
                self.cv.dup_cancel.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Called every loop turn: finishes an in-app run once its commands are done.
    pub fn tick(&mut self) {
        self.tick_dupes();
        self.tick_growth();
        if self.tab == T_CLEAN && self.cv.sub == HISTORY && self.cv.history_stale {
            self.refresh_history();
        }
        let finished = match &mut self.modal {
            Modal::Run(rv) if rv.then.is_some() && rv.job.is_done() => {
                let st = rv.job.lock();
                let msg = if st.cancelled {
                    "Cancelled.".to_string()
                } else if st.failed > 0 {
                    format!(
                        "{} of {} command(s) failed - see the output.",
                        st.failed, st.total
                    )
                } else {
                    "Commands finished.".to_string()
                };
                drop(st);
                rv.then.take().map(|t| (t, msg))
            }
            _ => None,
        };
        if let Some((t, msg)) = finished {
            self.after(t);
            self.flash(msg);
        }
    }

    /// True while an in-app run is still going (redraw more often, stop it on quit).
    pub fn running(&self) -> Option<&Arc<runner::Job>> {
        match &self.modal {
            Modal::Run(rv) if !rv.job.is_done() => Some(&rv.job),
            _ => None,
        }
    }

    pub fn after(&mut self, then: Then) {
        match then {
            Then::Nothing => {}
            Then::RescanStartup => self.rescan_startup(),
            Then::Recheck => self
                .checks
                .refresh(self.ctx, self.metrics.clone(), self.uid),
            Then::Remeasure(items) => {
                for it in items {
                    cleaner::measure(&it);
                }
            }
            Then::Updates => self.check_updates(),
        }
    }
}

fn startup_refusal(it: &StartupItem) -> Option<String> {
    if it.managed {
        return Some(format!(
            "{} is company-managed / security software - not changeable here.",
            it.label
        ));
    }
    if it.label.starts_with("com.apple.") {
        return Some("Apple system item - not changeable here.".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_act_on_the_row_that_was_shown() {
        let keys = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut p = Pos::default();
        // drawn: A on top, user hasn't moved
        assert_eq!(p.sync(&keys(&["A", "B", "C"])), Some(0));
        // list re-sorted before the key arrived: B is now first
        assert_eq!(p.sync_for_key(&keys(&["B", "A", "C"])), Some(1));
        // the next frame still stays at the top (no following until the user moves)
        assert_eq!(p.sync(&keys(&["B", "A", "C"])), Some(1));
        let mut q = Pos::default();
        assert_eq!(q.sync(&keys(&["A", "B"])), Some(0));
        assert_eq!(q.sync(&keys(&["B", "A"])), Some(0));
    }
}
