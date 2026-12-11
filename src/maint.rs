//! Health checks (with suggested fixes) and maintenance tasks.

use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::growth;
use crate::metrics::{self, Metrics};
use crate::safety::Ctx;
use crate::security;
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
            let found = security::suspicious(&items);
            add(if found.is_empty() {
                chk(
                    "Suspicious launch items",
                    St::Ok,
                    format!("none of {} (not an antivirus scan)", items.len()),
                    Fix::None,
                )
            } else {
                chk(
                    "Suspicious launch items",
                    St::Warn,
                    found
                        .iter()
                        .take(3)
                        .map(|f| format!("{}: {}", f.label, f.why))
                        .collect::<Vec<_>>()
                        .join("; ")
                        + &if found.len() > 3 {
                            format!(" (+{} more)", found.len() - 3)
                        } else {
                            String::new()
                        },
                    Fix::Goto(TAB_STARTUP, "Review them in Startup (Enter: details)"),
                )
            });
        });
        s.spawn(|| {
            let snaps = growth::load(ctx);
            add(match growth::latest_growth(&snaps) {
                Ok(g) if g.is_empty() => chk(
                    "Growth (7 days)",
                    St::Ok,
                    "no cleanup candidate grew by 100 MB or more",
                    Fix::None,
                ),
                Ok(g) => {
                    let top = g[0].1;
                    let text = g
                        .iter()
                        .take(3)
                        .map(|(p, d, n)| {
                            let name = Path::new(p)
                                .file_name()
                                .map(|x| x.to_string_lossy().into_owned())
                                .unwrap_or_else(|| ctx.tilde(p));
                            format!("{} {}", name, growth::label(*d, *n))
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    chk(
                        "Growth (7 days)",
                        if top >= 5 * 1024 * 1024 {
                            St::Warn
                        } else {
                            St::Info
                        },
                        text,
                        Fix::Goto(1, "See them in Cleaner (s: sort by growth)"),
                    )
                }
                Err(first) => chk(
                    "Growth (7 days)",
                    St::Info,
                    match first {
                        Some(d) => {
                            let (y, m, dd) = util::civil_from_days(d);
                            format!(
                                "first size snapshot {:04}-{:02}-{:02}; growth shows from tomorrow",
                                y, m, dd
                            )
                        }
                        None => "no size snapshot yet (open Cleaner, or the daily check takes one)"
                            .into(),
                    },
                    Fix::None,
                ),
            });
        });
        s.spawn(|| {
            if let Some((ver, days)) = security::xprotect() {
                let today = (util::now_secs() / 86400) as i64;
                let age = days.map(|d| today - d);
                let when = days
                    .map(|d| {
                        let (y, m, dd) = util::civil_from_days(d);
                        format!(", updated {:04}-{:02}-{:02}", y, m, dd)
                    })
                    .unwrap_or_default();
                let old = age.is_some_and(|a| a > security::XPROTECT_MAX_DAYS);
                add(chk(
                    "XProtect definitions",
                    if old { St::Warn } else { St::Ok },
                    if old {
                        format!(
                            "version {}{} - {} days old: turn on Security Responses",
                            ver,
                            when,
                            age.unwrap_or(0)
                        )
                    } else {
                        format!("version {}{}", ver, when)
                    },
                    if old {
                        open_settings(
                            "Open Software Update settings",
                            "x-apple.systempreferences:com.apple.Software-Update-Settings.extension",
                        )
                    } else {
                        Fix::None
                    },
                ));
            }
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

/// Maintenance task handled by the app (writes / removes a LaunchAgent), not by commands.
pub const SCHEDULE_TASK: &str = "Daily check notification";
pub const CHECK_LABEL: &str = "local.mac-doctor.check";
pub const CHECK_HOUR: i64 = 10;

pub fn check_plist_path(ctx: &Ctx) -> String {
    ctx.lib(&format!("LaunchAgents/{}.plist", CHECK_LABEL))
}

/// launchd job: `<exe> --check` every day at CHECK_HOUR:00 (run on wake if the Mac slept).
pub fn check_plist(exe: &str) -> plist::Value {
    let mut cal = plist::Dictionary::new();
    cal.insert("Hour".into(), CHECK_HOUR.into());
    cal.insert("Minute".into(), 0.into());
    let mut d = plist::Dictionary::new();
    d.insert("Label".into(), CHECK_LABEL.into());
    d.insert(
        "ProgramArguments".into(),
        plist::Value::Array(vec![exe.into(), "--check".into()]),
    );
    d.insert(
        "StartCalendarInterval".into(),
        plist::Value::Dictionary(cal),
    );
    d.insert("ProcessType".into(), "Background".into());
    d.insert("LowPriorityIO".into(), true.into());
    plist::Value::Dictionary(d)
}

/// Recent Items lists (Apple menu, Finder, per-app Open Recent). TCC-protected: only
/// readable with Full Disk Access.
fn recent_lists(ctx: &Ctx) -> Vec<String> {
    let base = ctx.lib("Application Support/com.apple.sharedfilelist");
    [
        "com.apple.LSSharedFileList.RecentDocuments.sfl3",
        "com.apple.LSSharedFileList.RecentApplications.sfl3",
        "com.apple.LSSharedFileList.RecentServers.sfl3",
        "com.apple.LSSharedFileList.RecentHosts.sfl3",
        "com.apple.LSSharedFileList.ApplicationRecentDocuments",
    ]
    .iter()
    .map(|n| format!("{}/{}", base, n))
    .filter(|p| crate::safety::lexists(p))
    .collect()
}

fn privacy_task(ctx: &Ctx) -> Task {
    let ql = Cmd::new(
        "Clear the Quick Look thumbnail cache",
        &["qlmanage", "-r", "cache"],
        false,
    );
    let lists = recent_lists(ctx);
    if lists.is_empty() {
        return Task {
            name: "Clear Quick Look thumbnails (privacy)",
            desc: "Previews of files you opened. Recent Items need Full Disk Access - or Apple menu > Recent Items > Clear Menu.",
            cmds: vec![ql],
        };
    }
    let mut argv = vec!["/usr/bin/trash"];
    argv.extend(lists.iter().map(|s| s.as_str()));
    Task {
        name: "Clear recent items and thumbnails (privacy)",
        desc: "Recent documents/apps/servers lists (to the Trash) and Quick Look previews of files you opened.",
        cmds: vec![
            Cmd::new("Move the Recent Items lists to the Trash", &argv, false),
            Cmd::new(
                "Reload them (sharedfilelistd restarts by itself)",
                &["killall", "sharedfilelistd"],
                false,
            ),
            ql,
        ],
    }
}

pub fn tasks() -> Vec<Task> {
    let wifi = wifi_device();
    let ctx = crate::safety::ctx();
    vec![
        Task {
            name: SCHEDULE_TASK,
            desc: "Check health every day at 10:00 and notify when something needs attention.",
            cmds: vec![],
        },
        privacy_task(ctx),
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
fn sample() -> Metrics {
    let mut s = metrics::Sampler::new();
    s.sample();
    std::thread::sleep(std::time::Duration::from_millis(600));
    s.sample();
    s.m
}

/// Show a macOS notification. The text goes in as an argument, never into the script.
pub fn notify(title: &str, msg: &str) {
    let _ = util::output_all(&[
        "/usr/bin/osascript".into(),
        "-e".into(),
        "on run argv".into(),
        "-e".into(),
        "display notification (item 2 of argv) with title (item 1 of argv)".into(),
        "-e".into(),
        "end run".into(),
        title.into(),
        msg.into(),
    ]);
}

/// The notification text for these checks, None when nothing is WARN or FAIL.
pub fn problems_summary(checks: &[Check]) -> Option<String> {
    let bad: Vec<&Check> = checks
        .iter()
        .filter(|c| matches!(c.status, St::Fail | St::Warn))
        .collect();
    if bad.is_empty() {
        return None;
    }
    let first = bad
        .iter()
        .take(2)
        .map(|c| format!("{}: {}", c.name, c.detail))
        .collect::<Vec<_>>()
        .join("; ");
    let s = format!("{} need attention - {}", bad.len(), first);
    Some(if s.chars().count() > 200 {
        s.chars().take(197).collect::<String>() + "..."
    } else {
        s
    })
}

/// `--check`: run the health checks, print WARN/FAIL ones, notify if there are any.
pub fn check_and_notify(ctx: &Ctx) {
    // today's sizes first, so "Growth (7 days)" builds up even if the app is never opened
    let sizes = growth::measure_candidates(ctx);
    let _ = growth::record(ctx, growth::today(), sizes);
    let m = sample();
    let uid = unsafe { libc::getuid() };
    let checks = run_checks(ctx, &m, uid);
    for c in checks
        .iter()
        .filter(|c| matches!(c.status, St::Fail | St::Warn))
    {
        println!("[{}] {}: {}", c.status.as_str(), c.name, c.detail);
    }
    match problems_summary(&checks) {
        Some(msg) => notify("Mac Doctor", &msg),
        None => println!("All checks OK."),
    }
}

pub fn print_report(ctx: &Ctx) {
    let m = &sample();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_agent_and_summary() {
        let v = check_plist("/opt/md/mac-doctor");
        let d = v.as_dictionary().unwrap();
        assert_eq!(d["Label"].as_string(), Some(CHECK_LABEL));
        let args: Vec<&str> = d["ProgramArguments"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_string())
            .collect();
        assert_eq!(args, ["/opt/md/mac-doctor", "--check"]);
        let cal = d["StartCalendarInterval"].as_dictionary().unwrap();
        assert_eq!(cal["Hour"].as_signed_integer(), Some(CHECK_HOUR));
        let ok = vec![
            chk("A", St::Ok, "fine", Fix::None),
            chk("B", St::Info, "x", Fix::None),
        ];
        assert_eq!(problems_summary(&ok), None);
        let bad = vec![
            chk("Disk", St::Fail, "5% free", Fix::None),
            chk("A", St::Ok, "fine", Fix::None),
            chk("XProtect", St::Warn, "old", Fix::None),
        ];
        assert_eq!(
            problems_summary(&bad).unwrap(),
            "2 need attention - Disk: 5% free; XProtect: old"
        );
    }

    #[test]
    fn privacy_task_without_lists_only_clears_thumbnails() {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(d.path().to_str().unwrap());
        let t = privacy_task(&ctx);
        assert_eq!(t.cmds.len(), 1);
        assert_eq!(t.cmds[0].argv, ["qlmanage", "-r", "cache"]);
        // with the lists present (readable), they go to the Trash, never rm
        let base = d
            .path()
            .join("Library/Application Support/com.apple.sharedfilelist");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(
            base.join("com.apple.LSSharedFileList.RecentDocuments.sfl3"),
            "x",
        )
        .unwrap();
        let t = privacy_task(&ctx);
        assert_eq!(t.cmds[0].argv[0], "/usr/bin/trash");
        assert!(t.cmds[0].argv[1].ends_with("RecentDocuments.sfl3"));
        assert_eq!(t.cmds.len(), 3);
    }
}
