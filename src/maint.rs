//! Health checks (with suggested fixes) and maintenance tasks.

use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::metrics::{self, Metrics};
use crate::safety::Ctx;
use crate::startup;
use crate::util::{self, Cmd, hbytes};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum St {
    Fail,
    Warn,
    Info,
    Ok,
}

impl St {
    pub fn as_str(self) -> &'static str {
        match self {
            St::Ok => "OK",
            St::Warn => "WARN",
            St::Fail => "FAIL",
            St::Info => "INFO",
        }
    }
}

#[derive(Clone, Debug)]
pub enum Fix {
    None,
    Cmds(Vec<Cmd>),
    /// Jump to a main tab (index).
    Goto(usize, &'static str),
    EmptyTrash,
}

#[derive(Clone, Debug)]
pub struct Check {
    pub name: &'static str,
    pub status: St,
    pub detail: String,
    pub fix: Fix,
}

fn chk(name: &'static str, status: St, detail: impl Into<String>, fix: Fix) -> Check {
    Check {
        name,
        status,
        detail: detail.into(),
        fix,
    }
}

fn open_settings(label: &str, url: &str) -> Fix {
    Fix::Cmds(vec![Cmd::new(label, &["open", url], false)])
}

fn contains(argv: &[&str], needle: &str) -> Option<bool> {
    let (_, out) = util::output_all(&argv.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    if out.trim().is_empty() {
        None
    } else {
        Some(out.contains(needle))
    }
}

/// Probe TCC-protected folders: Some(false) when access is refused.
pub fn has_full_disk_access(ctx: &Ctx) -> Option<bool> {
    let probes = [
        "/Library/Application Support/com.apple.TCC".to_string(),
        ctx.lib("Application Support/com.apple.TCC"),
        ctx.lib("Safari"),
        ctx.lib("Mail"),
        ctx.trash.clone(),
    ];
    let mut denied = false;
    for p in probes {
        match std::fs::read_dir(&p) {
            Ok(_) => return Some(true),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => denied = true,
            Err(_) => {}
        }
    }
    denied.then_some(false)
}

/// Trash size, or None when the Trash can't be read (no Full Disk Access).
pub fn trash_kb(ctx: &Ctx) -> Option<u64> {
    std::fs::read_dir(&ctx.trash).ok()?;
    Some(crate::cleaner::dir_kb(Path::new(&ctx.trash)))
}

pub const TAB_CLEANER: usize = 1;
pub const TAB_STARTUP: usize = 3;

pub fn run_checks(ctx: &Ctx, m: &Metrics, uid: u32) -> Vec<Check> {
    let mut out: Vec<Check> = Vec::new();
    let push = |v: &mut Vec<Check>, c: Check| v.push(c);

    // ---- metric-based
    if m.disk_total > 0 {
        let free_pct = m.disk_free as f64 * 100.0 / m.disk_total as f64;
        let st = if free_pct < 10.0 {
            St::Fail
        } else if free_pct < 20.0 {
            St::Warn
        } else {
            St::Ok
        };
        push(
            &mut out,
            chk(
                "Free disk space",
                st,
                format!(
                    "{} free of {} ({:.0}%)",
                    hbytes(m.disk_free),
                    hbytes(m.disk_total),
                    free_pct
                ),
                if st == St::Ok {
                    Fix::None
                } else {
                    Fix::Goto(TAB_CLEANER, "Open the Cleaner")
                },
            ),
        );
    }
    let st = match m.pressure {
        4 => St::Fail,
        2 => St::Warn,
        1 => St::Ok,
        _ => St::Info,
    };
    push(
        &mut out,
        chk(
            "Memory pressure",
            st,
            format!(
                "{} - {} used of {}, swap {}",
                m.pressure_str(),
                hbytes(m.mem_used),
                hbytes(m.mem_total),
                hbytes(m.swap_used)
            ),
            if st == St::Ok {
                Fix::None
            } else {
                Fix::Goto(2, "See which processes use memory")
            },
        ),
    );
    if m.mem_total > 0 {
        let st = if m.swap_used > m.mem_total / 2 {
            St::Warn
        } else {
            St::Ok
        };
        push(
            &mut out,
            chk(
                "Swap usage",
                st,
                format!("{} of swap in use", hbytes(m.swap_used)),
                if st == St::Ok {
                    Fix::None
                } else {
                    Fix::Goto(2, "Close memory-heavy apps or restart")
                },
            ),
        );
    }
    let days = m.uptime / 86400;
    push(
        &mut out,
        chk(
            "Uptime",
            if days >= 14 { St::Warn } else { St::Ok },
            format!(
                "{}{}",
                util::fmt_duration(m.uptime),
                if days >= 14 {
                    " - a restart applies updates and clears leaks"
                } else {
                    ""
                }
            ),
            Fix::None,
        ),
    );
    if let Some(b) = &m.battery {
        let (st, d) = match b.health {
            Some(h) if h < 80.0 => (
                St::Warn,
                format!(
                    "{:.0}% of design capacity, {} cycles - consider service",
                    h,
                    b.cycles.unwrap_or(0)
                ),
            ),
            Some(h) => (
                St::Ok,
                format!(
                    "{:.0}% of design capacity, {} cycles",
                    h,
                    b.cycles.unwrap_or(0)
                ),
            ),
            None => (St::Info, format!("{}%", b.percent)),
        };
        push(&mut out, chk("Battery health", st, d, Fix::None));
    }
    if m.thermal != "Nominal" && !m.thermal.is_empty() {
        push(
            &mut out,
            chk("Thermal state", St::Warn, m.thermal.clone(), Fix::None),
        );
    }

    // ---- command-based, run in parallel
    let results: Mutex<Vec<Check>> = Mutex::new(Vec::new());
    let add = |c: Check| results.lock().unwrap().push(c);
    std::thread::scope(|s| {
        s.spawn(|| match contains(&["csrutil", "status"], "enabled") {
            Some(true) => add(chk(
                "System Integrity Protection",
                St::Ok,
                "enabled",
                Fix::None,
            )),
            Some(false) => add(chk(
                "System Integrity Protection",
                St::Fail,
                "disabled - re-enable from Recovery: csrutil enable",
                Fix::None,
            )),
            None => {}
        });
        s.spawn(|| match contains(&["fdesetup", "status"], "FileVault is On") {
            Some(true) => add(chk("FileVault disk encryption", St::Ok, "on", Fix::None)),
            Some(false) => add(chk("FileVault disk encryption", St::Warn, "off - your data is readable if the Mac is stolen",
                open_settings("Open FileVault settings", "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?FileVault"))),
            None => {}
        });
        s.spawn(
            || match contains(&["spctl", "--status"], "assessments enabled") {
                Some(true) => add(chk("Gatekeeper", St::Ok, "enabled", Fix::None)),
                Some(false) => add(chk(
                    "Gatekeeper",
                    St::Fail,
                    "disabled - unsigned apps can run",
                    Fix::Cmds(vec![Cmd::new(
                        "Enable Gatekeeper",
                        &["spctl", "--global-enable"],
                        true,
                    )]),
                )),
                None => {}
            },
        );
        s.spawn(|| {
            match contains(
                &[
                    "/usr/libexec/ApplicationFirewall/socketfilterfw",
                    "--getglobalstate",
                ],
                "enabled",
            ) {
                Some(true) => add(chk("Firewall", St::Ok, "enabled", Fix::None)),
                Some(false) => add(chk(
                    "Firewall",
                    St::Warn,
                    "disabled",
                    Fix::Cmds(vec![Cmd::new(
                        "Turn on the firewall",
                        &[
                            "/usr/libexec/ApplicationFirewall/socketfilterfw",
                            "--setglobalstate",
                            "on",
                        ],
                        true,
                    )]),
                )),
                None => {}
            }
        });
        s.spawn(
            || match contains(&["mdutil", "-s", "/"], "Indexing enabled") {
                Some(true) => add(chk("Spotlight indexing", St::Ok, "enabled", Fix::None)),
                Some(false) => add(chk(
                    "Spotlight indexing",
                    St::Warn,
                    "disabled - search and Mail search won't work",
                    Fix::Cmds(vec![Cmd::new(
                        "Enable indexing",
                        &["mdutil", "-i", "on", "/"],
                        true,
                    )]),
                )),
                None => {}
            },
        );
        s.spawn(|| {
            if let Some(o) = util::output(&["diskutil", "info", "disk0"])
                && let Some(l) = o.lines().find(|l| l.contains("SMART Status"))
            {
                let v = l.split(':').nth(1).unwrap_or("").trim().to_string();
                let st = if v == "Verified" {
                    St::Ok
                } else if v == "Not Supported" {
                    St::Info
                } else {
                    St::Fail
                };
                add(chk(
                    "Internal SSD (SMART)",
                    st,
                    if st == St::Fail {
                        format!("{} - back up now", v)
                    } else {
                        v
                    },
                    Fix::None,
                ));
            }
        });
        s.spawn(|| match has_full_disk_access(ctx) {
            Some(true) => add(chk(
                "Full Disk Access",
                St::Ok,
                "granted to this terminal",
                Fix::None,
            )),
            Some(false) => add(chk(
                "Full Disk Access",
                St::Warn,
                "not granted to this terminal - scans miss Trash, Mail, Messages, Safari...",
                open_settings(
                    "Open Full Disk Access settings",
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles",
                ),
            )),
            None => {}
        });
        s.spawn(|| match trash_kb(ctx) {
            Some(kb) => {
                let st = if kb > 5 * 1024 * 1024 {
                    St::Warn
                } else {
                    St::Ok
                };
                add(chk(
                    "Trash",
                    st,
                    format!("{} in the Trash", util::hsize_kb(Some(kb))),
                    if kb > 0 { Fix::EmptyTrash } else { Fix::None },
                ));
            }
            None => add(chk(
                "Trash",
                St::Info,
                "size unknown - reading the Trash needs Full Disk Access",
                Fix::EmptyTrash,
            )),
        });
        s.spawn(|| {
            let items = startup::scan(ctx, uid);
            let orphans = items
                .iter()
                .filter(|i| i.orphaned() && !i.disabled && !i.managed)
                .count();
            let st = if orphans > 0 { St::Warn } else { St::Ok };
            add(chk(
                "Startup items",
                st,
                format!(
                    "{} launch agents/daemons, {} point to a missing program",
                    items.len(),
                    orphans
                ),
                if orphans > 0 {
                    Fix::Goto(TAB_STARTUP, "Review startup items (f: problems)")
                } else {
                    Fix::None
                },
            ));
        });
        s.spawn(|| {
            let mut panics = 0;
            let now = util::now_secs() as i64;
            for d in [
                "/Library/Logs/DiagnosticReports",
                "/Library/Logs/DiagnosticReports/Retired",
            ] {
                if let Ok(rd) = std::fs::read_dir(d) {
                    for e in rd.filter_map(Result::ok) {
                        let n = e.file_name().to_string_lossy().to_lowercase();
                        if n.contains("panic") {
                            use std::os::unix::fs::MetadataExt;
                            if e.metadata()
                                .map(|m| now - m.mtime() < 30 * 86400)
                                .unwrap_or(false)
                            {
                                panics += 1;
                            }
                        }
                    }
                }
            }
            add(chk(
                "Kernel panics (30 days)",
                if panics > 0 { St::Warn } else { St::Ok },
                if panics > 0 {
                    format!("{} panic report(s) - check Console > Crash Reports", panics)
                } else {
                    "none".into()
                },
                Fix::None,
            ));
        });
        s.spawn(|| {
            let mut crashes = 0;
            let now = util::now_secs() as i64;
            if let Ok(rd) = std::fs::read_dir(ctx.lib("Logs/DiagnosticReports")) {
                use std::os::unix::fs::MetadataExt;
                for e in rd.filter_map(Result::ok) {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if (n.ends_with(".ips") || n.ends_with(".crash"))
                        && e.metadata()
                            .map(|m| now - m.mtime() < 7 * 86400)
                            .unwrap_or(false)
                    {
                        crashes += 1;
                    }
                }
            }
            add(chk(
                "App crashes (7 days)",
                if crashes > 10 {
                    St::Warn
                } else if crashes > 0 {
                    St::Info
                } else {
                    St::Ok
                },
                format!(
                    "{} crash report(s) in ~/Library/Logs/DiagnosticReports",
                    crashes
                ),
                Fix::None,
            ));
        });
        s.spawn(|| {
            if let Some(o) = util::output(&["tmutil", "latestbackup"]) {
                let o = o.trim();
                if o.is_empty()
                    || o.contains("No machine directory")
                    || o.contains("not configured")
                {
                    add(chk(
                        "Time Machine",
                        St::Info,
                        "no recent backup found (or not configured)",
                        Fix::None,
                    ));
                } else {
                    add(chk(
                        "Time Machine",
                        St::Ok,
                        format!(
                            "latest: {}",
                            Path::new(o)
                                .file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        ),
                        Fix::None,
                    ));
                }
            }
        });
    });
    out.extend(results.into_inner().unwrap());
    out.sort_by(|a, b| (a.status, a.name).cmp(&(b.status, b.name)));
    out
}

// ------------------------------------------------------------------ tasks

#[derive(Clone, Debug)]
pub struct Task {
    pub name: &'static str,
    pub desc: &'static str,
    pub cmds: Vec<Cmd>,
}

impl Task {
    pub fn available(&self) -> bool {
        self.cmds.iter().all(|c| c.available())
    }
    pub fn needs_sudo(&self) -> bool {
        self.cmds.iter().any(|c| c.sudo)
    }
}

fn wifi_device() -> String {
    let out = util::output(&["networksetup", "-listallhardwareports"]).unwrap_or_default();
    let mut lines = out.lines();
    while let Some(l) = lines.next() {
        if (l.contains("Wi-Fi") || l.contains("AirPort"))
            && let Some(d) = lines.next().and_then(|d| d.strip_prefix("Device: "))
        {
            return d.trim().to_string();
        }
    }
    "en0".into()
}

const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

pub fn tasks() -> Vec<Task> {
    let wifi = wifi_device();
    vec![
        Task {
            name: "Flush DNS cache",
            desc: "Fixes sites that don't resolve after a DNS or VPN change.",
            cmds: vec![
                Cmd::new(
                    "Flush directory cache",
                    &["dscacheutil", "-flushcache"],
                    true,
                ),
                Cmd::new(
                    "Restart mDNSResponder",
                    &["killall", "-HUP", "mDNSResponder"],
                    true,
                ),
            ],
        },
        Task {
            name: "Free inactive memory (purge)",
            desc: "Drops file caches. Helps briefly; macOS refills them as needed.",
            cmds: vec![Cmd::new("Purge disk cache", &["purge"], true)],
        },
        Task {
            name: "Rebuild Spotlight index",
            desc: "Fixes missing search results. Re-indexing takes a while and uses CPU.",
            cmds: vec![Cmd::new(
                "Erase and rebuild index for /",
                &["mdutil", "-E", "/"],
                true,
            )],
        },
        Task {
            name: "Rebuild Launch Services database",
            desc: "Fixes duplicate 'Open With' entries and wrong default apps.",
            cmds: vec![Cmd::new(
                "Re-register apps",
                &[
                    LSREGISTER, "-r", "-domain", "local", "-domain", "system", "-domain", "user",
                ],
                false,
            )],
        },
        Task {
            name: "Reset Quick Look",
            desc: "Fixes blank or stale previews and thumbnails.",
            cmds: vec![
                Cmd::new("Reset generators", &["qlmanage", "-r"], false),
                Cmd::new("Reset thumbnail cache", &["qlmanage", "-r", "cache"], false),
            ],
        },
        Task {
            name: "Restart Dock, Finder and menu bar",
            desc: "Fixes a frozen Dock, Finder or menu bar extras.",
            cmds: vec![
                Cmd::new("Restart Dock", &["killall", "Dock"], false),
                Cmd::new("Restart Finder", &["killall", "Finder"], false),
                Cmd::new("Restart menu bar", &["killall", "SystemUIServer"], false),
            ],
        },
        Task {
            name: "Thin Time Machine local snapshots",
            desc: "Frees 'purgeable' space held by local APFS snapshots.",
            cmds: vec![
                Cmd::new(
                    "List snapshots",
                    &["tmutil", "listlocalsnapshots", "/"],
                    false,
                ),
                Cmd::new(
                    "Thin snapshots",
                    &["tmutil", "thinlocalsnapshots", "/", "999999999999", "4"],
                    true,
                ),
            ],
        },
        Task {
            name: "Verify startup volume",
            desc: "Read-only APFS check of the system disk (diskutil verifyVolume).",
            cmds: vec![Cmd::new(
                "Verify /",
                &["diskutil", "verifyVolume", "/"],
                false,
            )],
        },
        Task {
            name: "Check for macOS updates",
            desc: "Lists available software updates (does not install).",
            cmds: vec![Cmd::new(
                "List updates",
                &["softwareupdate", "--list"],
                false,
            )],
        },
        Task {
            name: "Renew Wi-Fi DHCP lease",
            desc: "Fixes 'connected but no internet' after switching networks.",
            cmds: vec![Cmd::new(
                &format!("Renew DHCP on {}", wifi),
                &["ipconfig", "set", &wifi, "DHCP"],
                true,
            )],
        },
        Task {
            name: "Restart Bluetooth",
            desc: "Fixes stuck Bluetooth devices. Connected devices drop for a moment.",
            cmds: vec![Cmd::new(
                "Restart bluetoothd",
                &["pkill", "bluetoothd"],
                true,
            )],
        },
        Task {
            name: "Clear font caches",
            desc: "Fixes garbled or missing fonts. Restart the Mac afterwards.",
            cmds: vec![Cmd::new(
                "Remove font databases",
                &["atsutil", "databases", "-remove"],
                true,
            )],
        },
        Task {
            name: "Homebrew: update, upgrade, cleanup, doctor",
            desc: "Keeps Homebrew packages current and removes old versions.",
            cmds: vec![
                Cmd::new("brew update", &["brew", "update"], false),
                Cmd::new("brew upgrade", &["brew", "upgrade"], false),
                Cmd::new("brew cleanup", &["brew", "cleanup", "--prune=all"], false),
                Cmd::new("brew doctor", &["brew", "doctor"], false),
            ],
        },
        Task {
            name: "Delete unavailable simulators",
            desc: "Removes iOS simulators whose runtime is no longer installed.",
            cmds: vec![Cmd::new(
                "simctl delete unavailable",
                &["xcrun", "simctl", "delete", "unavailable"],
                false,
            )],
        },
    ]
}

/// Shared, refreshable check results.
pub struct Checks {
    pub list: Arc<Mutex<Vec<Check>>>,
    pub running: Arc<std::sync::atomic::AtomicBool>,
}

impl Checks {
    pub fn new() -> Checks {
        Checks {
            list: Default::default(),
            running: Default::default(),
        }
    }

    pub fn refresh(&self, ctx: &'static Ctx, metrics: Arc<Mutex<Metrics>>, uid: u32) {
        use std::sync::atomic::Ordering;
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let list = self.list.clone();
        let running = self.running.clone();
        std::thread::spawn(move || {
            let _done = crate::util::ClearOnDrop(running); // also if a check panics
            // wait for the first real sample
            for _ in 0..40 {
                if metrics.lock().unwrap().samples > 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let m = metrics.lock().unwrap().clone();
            let r = run_checks(ctx, &m, uid);
            *list.lock().unwrap() = r;
        });
    }
}

/// Non-interactive report (`--report`).
pub fn print_report(ctx: &Ctx) {
    let mut s = metrics::Sampler::new();
    s.sample();
    std::thread::sleep(std::time::Duration::from_millis(600));
    s.sample();
    let m = &s.m;
    let i = &m.info;
    println!(
        "== {} | {} | {} | {} cores | {} RAM",
        i.host,
        i.model,
        i.chip,
        i.cores,
        hbytes(i.mem_total)
    );
    println!(
        "   {} | up {} | load {:.2} {:.2} {:.2}",
        i.os,
        util::fmt_duration(m.uptime),
        m.load[0],
        m.load[1],
        m.load[2]
    );
    println!("CPU     {:5.1}%", m.cpu);
    println!(
        "Memory  {} / {} used, pressure {}, swap {}",
        hbytes(m.mem_used),
        hbytes(m.mem_total),
        m.pressure_str(),
        hbytes(m.swap_used)
    );
    println!(
        "Disk    {} free of {}",
        hbytes(m.disk_free),
        hbytes(m.disk_total)
    );
    if let Some(b) = &m.battery {
        println!(
            "Battery {}% {} ({}) cycles {} health {}",
            b.percent,
            b.state,
            b.source,
            b.cycles.map(|c| c.to_string()).unwrap_or("?".into()),
            b.health.map(|h| format!("{:.0}%", h)).unwrap_or("?".into())
        );
    }
    println!("Thermal {}", m.thermal);
    let mut top = m.procs.clone();
    top.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
    println!("\nTop CPU:");
    for p in top.iter().take(5) {
        println!(
            "  {:>7} {:>6.1}% {:>9}  {}",
            p.pid,
            p.cpu,
            hbytes(p.mem),
            p.name
        );
    }
    println!("\nHealth checks:");
    let uid = unsafe { libc::getuid() };
    for c in run_checks(ctx, m, uid) {
        println!("  [{:<4}] {:<28} {}", c.status.as_str(), c.name, c.detail);
    }
}
