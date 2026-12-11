//! Live system metrics, sampled on a background thread.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sysinfo::{Networks, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use crate::util;

pub const HIST: usize = 240;
pub const DATA_VOL: &str = "/System/Volumes/Data";
/// Default sampling interval (like htop's default delay).
pub const DEFAULT_INTERVAL: f64 = 1.5;
/// `ps` (~25 ms for ~750 processes) only fills in other users' processes, so it runs less often.
const PS_EVERY: Duration = Duration::from_secs(5);

/// Set by the UI: the per-process list is only collected while a tab shows it.
pub static WANT_PROCS: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Default, Debug)]
pub struct SysInfo {
    pub model: String,
    pub chip: String,
    pub os: String,
    pub host: String,
    pub cores: usize,
    pub mem_total: u64,
}

#[derive(Clone, Default, Debug)]
pub struct Battery {
    pub percent: u32,
    pub source: String,
    pub state: String,
    pub remaining: String,
    pub cycles: Option<u32>,
    pub health: Option<f32>,
}

#[derive(Clone, Default, Debug)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub user: String,
    pub name: String,
    pub cpu: f32,
    pub mem: u64,
    pub run_time: u64,
    pub cmd: String,
    pub exe: String,
}

#[derive(Clone, Default, Debug)]
pub struct Metrics {
    pub info: SysInfo,
    pub cpu: f32,
    pub per_core: Vec<f32>,
    pub cpu_hist: VecDeque<u64>,
    pub mem_total: u64,
    pub mem_used: u64,
    pub mem_avail: u64,
    pub mem_hist: VecDeque<u64>,
    pub swap_total: u64,
    pub swap_used: u64,
    /// kern.memorystatus_vm_pressure_level: 1 normal, 2 warning, 4 critical
    pub pressure: i32,
    pub load: [f64; 3],
    pub uptime: u64,
    pub rx_rate: u64,
    pub tx_rate: u64,
    pub rx_hist: VecDeque<u64>,
    pub tx_hist: VecDeque<u64>,
    pub disk_total: u64,
    pub disk_free: u64,
    pub battery: Option<Battery>,
    pub thermal: String,
    pub procs: Vec<ProcInfo>,
    pub samples: u64,
}

impl Metrics {
    pub fn pressure_str(&self) -> &'static str {
        match self.pressure {
            1 => "Normal",
            2 => "Warning",
            4 => "Critical",
            _ => "?",
        }
    }
    pub fn mem_pct(&self) -> f64 {
        if self.mem_total == 0 {
            0.0
        } else {
            self.mem_used as f64 / self.mem_total as f64
        }
    }
    pub fn disk_used_pct(&self) -> f64 {
        if self.disk_total == 0 {
            0.0
        } else {
            1.0 - self.disk_free as f64 / self.disk_total as f64
        }
    }
}

fn push_hist(h: &mut VecDeque<u64>, v: u64) {
    if h.len() >= HIST {
        h.pop_front();
    }
    h.push_back(v);
}

pub fn sysctl_i32(name: &str) -> Option<i32> {
    let c = CString::new(name).ok()?;
    let mut v: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    let r = unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            &mut v as *mut i32 as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0).then_some(v)
}

pub fn sysctl_str(name: &str) -> Option<String> {
    util::output(&["sysctl", "-n", name])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// (total, available-to-user) bytes of a volume.
pub fn disk_space(path: &str) -> Option<(u64, u64)> {
    let c = CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let fr = st.f_frsize as u64;
    Some((st.f_blocks as u64 * fr, st.f_bavail as u64 * fr))
}

pub fn data_volume() -> &'static str {
    if std::path::Path::new(DATA_VOL).is_dir() {
        DATA_VOL
    } else {
        "/"
    }
}

fn find_num(text: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{}\"", key);
    let i = text.find(&pat)? + pat.len();
    let rest = text[i..].trim_start_matches([' ', '=']);
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

pub fn read_battery() -> Option<Battery> {
    let out = util::output(&["pmset", "-g", "batt"])?;
    let source = out
        .lines()
        .next()
        .and_then(|l| l.split('\'').nth(1))
        .unwrap_or("")
        .to_string();
    let line = out.lines().find(|l| l.contains("InternalBattery"))?;
    let after = line.split('\t').nth(1).unwrap_or(line);
    let parts: Vec<&str> = after.split(';').map(|s| s.trim()).collect();
    let percent = parts.first()?.trim_end_matches('%').parse().ok()?;
    let state = parts.get(1).unwrap_or(&"").to_string();
    let remaining = parts
        .get(2)
        .map(|s| s.split(" present").next().unwrap_or("").trim().to_string())
        .unwrap_or_default();
    let mut b = Battery {
        percent,
        source,
        state,
        remaining,
        ..Default::default()
    };
    if let Some(io) = util::output(&["ioreg", "-rn", "AppleSmartBattery"]) {
        b.cycles = find_num(&io, "CycleCount").map(|v| v as u32);
        if let (Some(raw), Some(design)) = (
            find_num(&io, "AppleRawMaxCapacity"),
            find_num(&io, "DesignCapacity"),
        ) && design > 0
        {
            b.health = Some(raw as f32 * 100.0 / design as f32);
        }
    }
    Some(b)
}

pub fn read_thermal() -> String {
    match util::output(&["pmset", "-g", "therm"]) {
        Some(o)
            if o.contains("No thermal warning level has been recorded") || o.trim().is_empty() =>
        {
            "Nominal".into()
        }
        Some(o) => o
            .lines()
            .find(|l| l.contains("CPU_Speed_Limit") || l.to_lowercase().contains("warning level"))
            .map(|l| l.trim().to_string())
            .unwrap_or_else(|| "Nominal".into()),
        None => "?".into(),
    }
}

pub fn read_info(sys: &System) -> SysInfo {
    let os = match (
        util::output(&["sw_vers", "-productVersion"]),
        util::output(&["sw_vers", "-buildVersion"]),
    ) {
        (Some(v), Some(b)) => format!("macOS {} ({})", v.trim(), b.trim()),
        _ => System::long_os_version().unwrap_or_default(),
    };
    SysInfo {
        model: sysctl_str("hw.model").unwrap_or_default(),
        chip: sysctl_str("machdep.cpu.brand_string").unwrap_or_default(),
        os,
        host: System::host_name().unwrap_or_default(),
        cores: sys.cpus().len(),
        mem_total: sys.total_memory(),
    }
}

fn user_name(uid: u32, cache: &mut HashMap<u32, String>) -> String {
    cache
        .entry(uid)
        .or_insert_with(|| unsafe {
            let pw = libc::getpwuid(uid);
            if pw.is_null() || (*pw).pw_name.is_null() {
                uid.to_string()
            } else {
                CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
            }
        })
        .clone()
}

/// "[[dd-]hh:]mm:ss" -> seconds
fn parse_etime(s: &str) -> Option<u64> {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let mut secs = 0u64;
    for part in rest.split(':') {
        secs = secs * 60 + part.parse::<u64>().ok()?;
    }
    Some(days * 86400 + secs)
}

/// pid -> (uid, rss KB, age seconds, %cpu) for every process.
fn ps_table() -> HashMap<u32, (u32, u64, u64, f32)> {
    let mut m = HashMap::new();
    if let Some(out) = util::output(&["ps", "-axo", "pid=,uid=,rss=,etime=,%cpu="]) {
        for l in out.lines() {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() == 5
                && let (Ok(pid), Ok(uid), Ok(rss), Some(age)) =
                    (f[0].parse(), f[1].parse(), f[2].parse(), parse_etime(f[3]))
            {
                m.insert(pid, (uid, rss, age, f[4].parse().unwrap_or(0.0)));
            }
        }
    }
    m
}

pub struct Sampler {
    sys: System,
    nets: Option<Networks>,
    users: HashMap<u32, String>,
    last_net: Option<Instant>,
    last_slow: Option<Instant>,
    /// Collect the per-process list this sample (the costly part).
    pub want_procs: bool,
    ps_cache: HashMap<u32, (u32, u64, u64, f32)>,
    last_ps: Option<Instant>,
    pub m: Metrics,
}

impl Sampler {
    pub fn new() -> Sampler {
        let mut sys = System::new().expect("sysinfo init");
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let info = read_info(&sys);
        let nets = Networks::new().ok();
        Sampler {
            sys,
            nets,
            users: HashMap::new(),
            last_net: None,
            last_slow: None,
            want_procs: true,
            ps_cache: HashMap::new(),
            last_ps: None,
            m: Metrics {
                info,
                ..Default::default()
            },
        }
    }

    pub fn sample(&mut self) {
        let m = &mut self.m;
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        m.cpu = self.sys.global_cpu_usage();
        m.per_core = self.sys.cpus().iter().map(|c| c.usage()).collect();
        push_hist(&mut m.cpu_hist, m.cpu.round() as u64);
        m.mem_total = self.sys.total_memory();
        m.mem_avail = self.sys.available_memory();
        m.mem_used = self.sys.used_memory();
        let mp = (m.mem_pct() * 100.0).round() as u64;
        push_hist(&mut m.mem_hist, mp);
        m.swap_total = self.sys.total_swap();
        m.swap_used = self.sys.used_swap();
        m.pressure = sysctl_i32("kern.memorystatus_vm_pressure_level").unwrap_or(0);
        if let Ok(l) = System::load_average() {
            m.load = [l.one, l.five, l.fifteen];
        }
        m.uptime = System::uptime().unwrap_or(0);

        if let Some(nets) = self.nets.as_mut() {
            nets.refresh(true);
            let now = Instant::now();
            let (mut rx, mut tx) = (0u64, 0u64);
            for (name, d) in nets.iter() {
                let n = name.to_string_lossy();
                if n.starts_with("lo")
                    || n.starts_with("utun")
                    || n.starts_with("awdl")
                    || n.starts_with("llw")
                {
                    continue;
                }
                rx += d.received();
                tx += d.transmitted();
            }
            if let Some(prev) = self.last_net {
                let dt = now.duration_since(prev).as_secs_f64().max(0.1);
                m.rx_rate = (rx as f64 / dt) as u64;
                m.tx_rate = (tx as f64 / dt) as u64;
                push_hist(&mut m.rx_hist, m.rx_rate / 1024);
                push_hist(&mut m.tx_hist, m.tx_rate / 1024);
            }
            self.last_net = Some(now);
        }

        if self
            .last_slow
            .is_none_or(|t| t.elapsed() > Duration::from_secs(15))
        {
            self.last_slow = Some(Instant::now());
            if let Some((t, f)) = disk_space(data_volume()) {
                m.disk_total = t;
                m.disk_free = f;
            }
            // with events running these arrive by themselves (events.rs)
            if !crate::events::POWER_LIVE.load(Ordering::Relaxed) {
                m.battery = read_battery();
            }
            if !crate::events::THERMAL_LIVE.load(Ordering::Relaxed) {
                m.thermal = read_thermal();
            }
        } else if m.samples.is_multiple_of(5)
            && let Some((t, f)) = disk_space(data_volume())
        {
            m.disk_total = t;
            m.disk_free = f;
        }

        if self.want_procs {
            self.sample_procs();
        }
        self.m.samples += 1;
    }

    fn sample_procs(&mut self) {
        let m = &mut self.m;
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_memory()
                .with_cpu()
                .with_exe(UpdateKind::OnlyIfNotSet)
                .with_cmd(UpdateKind::OnlyIfNotSet)
                .with_user(UpdateKind::OnlyIfNotSet),
        );
        // sysinfo can't read other users' processes without root; `ps` can (uid, rss, age).
        if self.last_ps.is_none_or(|t| t.elapsed() >= PS_EVERY) {
            self.ps_cache = ps_table();
            self.last_ps = Some(Instant::now());
        }
        let ps = &self.ps_cache;
        let mut procs = Vec::with_capacity(self.sys.processes().len());
        for (pid, p) in self.sys.processes() {
            let pid = pid.as_u32();
            let extra = ps.get(&pid);
            let uid = p
                .user_id()
                .map(|u| **u)
                .or(extra.map(|e| e.0))
                .unwrap_or(u32::MAX);
            let mut mem = p.memory();
            let mut run_time = p.run_time();
            let mut cpu = p.cpu_usage();
            if let Some(&(_, rss_kb, age, pcpu)) = extra {
                if mem == 0 {
                    // not readable by sysinfo (other user's process): use ps values
                    mem = rss_kb * 1024;
                    cpu = pcpu;
                }
                if run_time == 0 || run_time > m.uptime {
                    run_time = age;
                }
            }
            let cmd = p
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            procs.push(ProcInfo {
                pid,
                ppid: p.parent().map(|x| x.as_u32()).unwrap_or(0),
                uid,
                user: if uid == u32::MAX {
                    "?".into()
                } else {
                    user_name(uid, &mut self.users)
                },
                name: p.name().to_string_lossy().into_owned(),
                cpu,
                mem,
                run_time,
                cmd,
                exe: p
                    .exe()
                    .map(|e| e.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            });
        }
        m.procs = procs;
    }
}

/// Start the background sampler. The shared copy is replaced after every sample.
pub fn spawn(interval: Duration) -> Arc<Mutex<Metrics>> {
    let shared = Arc::new(Mutex::new(Metrics::default()));
    crate::events::start(shared.clone());
    let out = shared.clone();
    std::thread::spawn(move || {
        let mut s = Sampler::new();
        let ev = crate::events::STATE.lock().unwrap().clone();
        crate::events::apply(&ev, &mut s.m);
        *out.lock().unwrap() = s.m.clone();
        std::thread::sleep(Duration::from_millis(250));
        loop {
            s.want_procs = WANT_PROCS.load(Ordering::Relaxed);
            s.sample();
            // read the event values while holding the shared lock, so an event published
            // between reading and storing can't be overwritten by this older snapshot
            // (events::publish never holds STATE while it waits for this lock)
            {
                // scoped: the lock must be released before the sleep below
                let mut g = out.lock().unwrap();
                let ev = crate::events::STATE.lock().unwrap().clone();
                crate::events::apply(&ev, &mut s.m);
                *g = s.m.clone();
            }
            std::thread::sleep(interval);
        }
    });
    shared
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioreg_numbers() {
        let s = r#"  |   "CycleCount" = 95
  |   "BatteryData" = {"AppleRawMaxCapacity"=4223,"DesignCapacity"=4629}"#;
        assert_eq!(find_num(s, "CycleCount"), Some(95));
        assert_eq!(find_num(s, "AppleRawMaxCapacity"), Some(4223));
        assert_eq!(find_num(s, "DesignCapacity"), Some(4629));
    }

    #[test]
    fn etime() {
        assert_eq!(
            parse_etime("02-06:43:58"),
            Some(2 * 86400 + 6 * 3600 + 43 * 60 + 58)
        );
        assert_eq!(parse_etime("43:58"), Some(43 * 60 + 58));
        assert_eq!(parse_etime("x"), None);
    }
}
