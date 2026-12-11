mod app;
mod btm;
mod cleaner;
mod config;
mod dupes;
mod events;
mod ext;
mod growth;
mod history;
mod maint;
mod managed;
mod metrics;
mod net;
mod runner;
mod safety;
mod security;
mod startup;
mod theme;
mod ui;
mod uninstall;
mod updates;
mod util;

use std::io::{IsTerminal, Write};
use std::time::Duration;

use clap::Parser;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::crossterm::{cursor, execute, terminal};

use crate::util::Cmd;

#[derive(Parser, Clone, Debug)]
#[command(
    name = "macdoctor",
    version,
    about = "macOS system doctor: resources, disk cleanup, processes, startup items, maintenance"
)]
pub struct Args {
    /// Hide cleaner candidates smaller than this (MB)
    #[arg(long, default_value_t = 100)]
    pub min_mb: u64,
    /// Age in days counted as old / inactive
    #[arg(long, default_value_t = 90)]
    pub days: u64,
    /// Large-file threshold (MB)
    #[arg(long, default_value_t = 1024)]
    pub large_mb: u64,
    /// Skip the large-file and application scans
    #[arg(long)]
    pub quick: bool,
    /// Print a one-shot system + health report and exit (no TUI)
    #[arg(long)]
    pub report: bool,
    /// Run the health checks, print problems and show a notification if any (no TUI;
    /// what the daily LaunchAgent from Maintenance > Tasks runs)
    #[arg(long)]
    pub check: bool,
    /// Seconds between samples of CPU, memory, network and processes (0.5-10)
    #[arg(long, default_value_t = metrics::DEFAULT_INTERVAL, value_parser = parse_interval)]
    pub interval: f64,
    /// Also check apps' own update feeds (Sparkle) online when Maintenance > Updates opens
    #[arg(long)]
    pub check_updates: bool,
    /// Colour theme (default: the last one picked with `t`, else dark)
    #[arg(long, value_enum)]
    pub theme: Option<theme::Theme>,
}

extern "C" fn ignore_signal(_: libc::c_int) {}

/// Keeps Ctrl-C / Ctrl-\ from killing macdoctor while a command runs in the terminal: the
/// child still gets them (a handler, unlike SIG_IGN, is reset to the default on exec).
struct SigGuard([libc::sighandler_t; 2]);

impl SigGuard {
    fn new() -> SigGuard {
        let h = ignore_signal as *const () as libc::sighandler_t;
        unsafe {
            SigGuard([
                libc::signal(libc::SIGINT, h),
                libc::signal(libc::SIGQUIT, h),
            ])
        }
    }
}

impl Drop for SigGuard {
    fn drop(&mut self) {
        unsafe {
            libc::signal(libc::SIGINT, self.0[0]);
            libc::signal(libc::SIGQUIT, self.0[1]);
        }
    }
}

/// Raise the open-files soft limit (terminals on macOS start at 256) to what the system
/// allows. Size walks run in parallel; the walks themselves close each directory before
/// recursing, this is headroom for everything else running at the same time.
fn raise_fd_limit() {
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
            return;
        }
        // macOS refuses more than OPEN_MAX (10240) for the soft limit
        let want = rl.rlim_max.min(10240);
        if rl.rlim_cur < want {
            rl.rlim_cur = want;
            libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
        }
    }
}

fn parse_interval(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(v) if v.is_finite() && (0.5..=10.0).contains(&v) => Ok(v),
        _ => Err("must be a number of seconds from 0.5 to 10".into()),
    }
}

/// Leave the TUI, run commands with the real terminal (so sudo can prompt), come back.
fn run_in_terminal(term: &mut DefaultTerminal, cmds: &[Cmd]) -> std::io::Result<()> {
    let _sig = SigGuard::new();
    terminal::disable_raw_mode()?;
    execute!(
        std::io::stdout(),
        terminal::LeaveAlternateScreen,
        cursor::Show
    )?;
    for c in cmds {
        // labels/paths come from file names and plists: no raw escape sequences to the tty
        println!(
            "\n\x1b[1;34m==> {}\x1b[0m\n$ {}",
            util::printable(&c.label),
            util::printable(&c.display())
        );
        let Some(argv) = c.full_argv() else {
            println!(
                "\x1b[31mnot run: `{}` is not in /usr/bin, /bin, /usr/sbin or /sbin\x1b[0m",
                util::printable(&c.argv[0])
            );
            continue;
        };
        // run from HOME, not wherever macdoctor was started: npx/yarn would otherwise pick
        // up ./node_modules/.bin or ./.yarnrc of an untrusted checkout
        match std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&safety::ctx().home)
            .status()
        {
            Ok(s) if s.success() => {}
            Ok(s) => println!(
                "\x1b[33m(exit status {})\x1b[0m",
                s.code().map(|c| c.to_string()).unwrap_or("signal".into())
            ),
            Err(e) => println!("\x1b[31mcould not run: {}\x1b[0m", e),
        }
    }
    print!("\nPress Enter to return to Mac Doctor...");
    std::io::stdout().flush()?;
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    execute!(
        std::io::stdout(),
        terminal::EnterAlternateScreen,
        cursor::Hide
    )?;
    terminal::enable_raw_mode()?;
    term.clear()?;
    Ok(())
}

fn run(term: &mut DefaultTerminal, args: Args) -> anyhow::Result<u64> {
    let mut app = app::App::new(args);
    loop {
        app.tick();
        term.draw(|f| ui::draw(f, &mut app))?;
        if let Some(action) = app.deferred.take() {
            app.execute(action);
            app.busy = None;
            continue;
        }
        if let Some((cmds, then)) = app.terminal_request.take() {
            run_in_terminal(term, &cmds)?;
            app.after(then);
            continue;
        }
        if app.quit {
            if let Some(job) = app.running() {
                job.cancel();
            }
            break;
        }
        if let Some(p) = util::BG_PANIC
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            app.flash(format!("Background task failed: {}", p));
        }
        // live command output: redraw more often
        let wait = if app.running().is_some() { 100 } else { 250 };
        if event::poll(Duration::from_millis(wait))?
            && let Event::Key(k) = event::read()?
            && k.kind == KeyEventKind::Press
        {
            app.on_key(k);
        }
    }
    Ok(app.trashed_kb)
}

/// Flags from the command line; a value not given there comes from the saved settings
/// (`config.rs`), else the built-in default.
fn parse_args() -> Args {
    use clap::parser::ValueSource;
    use clap::{CommandFactory, FromArgMatches};
    let m = Args::command().get_matches();
    let mut a = Args::from_arg_matches(&m).unwrap_or_else(|e| e.exit());
    let c = config::load(safety::ctx());
    let unset = |id: &str| m.value_source(id) != Some(ValueSource::CommandLine);
    if unset("min_mb")
        && let Some(v) = c.min_mb
    {
        a.min_mb = v;
    }
    if unset("days")
        && let Some(v) = c.days
    {
        a.days = v;
    }
    if unset("large_mb")
        && let Some(v) = c.large_mb
    {
        a.large_mb = v;
    }
    if unset("interval")
        && let Some(v) = c.interval
    {
        a.interval = v;
    }
    a
}

fn main() {
    // before anything reads settings, history or snapshots from it
    let _ = config::migrate_data_dir(safety::ctx());
    let args = parse_args();
    if !cfg!(target_os = "macos") {
        eprintln!("macdoctor is for macOS only.");
        std::process::exit(1);
    }
    raise_fd_limit();
    if args.report {
        maint::print_report(safety::ctx());
        return;
    }
    if args.check {
        maint::check_and_notify(safety::ctx());
        return;
    }
    if !std::io::stdout().is_terminal() {
        eprintln!("Run this in a terminal (or use --report).");
        std::process::exit(1);
    }
    theme::set(
        args.theme
            .or_else(|| theme::load(safety::ctx()))
            .unwrap_or(theme::Theme::Dark),
    );
    // rayon jobs (size walks) report panics through the hook below instead of aborting
    let _ = rayon::ThreadPoolBuilder::new()
        .panic_handler(|_| {})
        .build_global();
    let mut term = ratatui::init();
    // ratatui's hook restores the terminal on *any* panic; only do that for the main thread.
    // A background thread's panic is shown in the TUI, which keeps running.
    let restore_and_report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some("main") {
            restore_and_report(info);
        } else {
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".into());
            let at = info
                .location()
                .map(|l| format!(" at {}:{}", l.file(), l.line()))
                .unwrap_or_default();
            *util::BG_PANIC.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(format!("{}{}", msg, at));
        }
    }));
    let res = run(&mut term, args);
    ratatui::restore();
    match res {
        Ok(kb) if kb > 0 => println!(
            "Moved {} to Trash this session. Empty the Trash to free the space.",
            util::hsize_kb(Some(kb))
        ),
        Ok(_) => {}
        Err(e) => eprintln!("error: {:#}", e),
    }
    // don't wait for background scans
    std::process::exit(0);
}
