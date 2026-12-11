//! Event-driven metrics: values macOS announces when they change, so they are not polled.
//!
//! - thermal pressure: notify(3) `com.apple.system.thermalpressurelevel` (+ its state value)
//! - power source / battery: notify(3) `com.apple.system.powersources*` (IOKit's IOPS keys)
//! - memory pressure: libdispatch `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`
//!
//! notify(3) posts are read from one file descriptor on a background thread (no blocks, no
//! run loop needed). When an event arrives the new value is stored in `STATE` and patched into
//! the shared `Metrics` at once; the sampler copies `STATE` into every sample it publishes.
//! Whatever could not be registered keeps being polled by the sampler.

use std::ffi::{CString, c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::metrics::{self, Battery, Metrics};

const NOTIFY_STATUS_OK: u32 = 0;
const NOTIFY_REUSE: c_int = 1;

const THERMAL: &str = "com.apple.system.thermalpressurelevel";
/// kIOPSNotifyAnyPowerSource: any change (source, percent, time remaining, ...)
const POWER: &str = "com.apple.system.powersources";
/// kIOPSNotifyPowerSource: switched between AC and battery
const POWER_SOURCE: &str = "com.apple.system.powersources.source";
/// kIOPSNotifyPercentChange
const POWER_PERCENT: &str = "com.apple.system.powersources.percent";

const DISPATCH_MEMORYPRESSURE_NORMAL: usize = 0x1;
const DISPATCH_MEMORYPRESSURE_WARN: usize = 0x2;
const DISPATCH_MEMORYPRESSURE_CRITICAL: usize = 0x4;

unsafe extern "C" {
    fn notify_register_file_descriptor(
        name: *const c_char,
        notify_fd: *mut c_int,
        flags: c_int,
        out_token: *mut c_int,
    ) -> u32;
    fn notify_register_check(name: *const c_char, out_token: *mut c_int) -> u32;
    fn notify_get_state(token: c_int, state: *mut u64) -> u32;
    #[cfg(test)]
    fn notify_post(name: *const c_char) -> u32;

    static _dispatch_source_type_memorypressure: u8;
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
    fn dispatch_source_create(
        kind: *const c_void,
        handle: usize,
        mask: usize,
        queue: *mut c_void,
    ) -> *mut c_void;
    fn dispatch_set_context(object: *mut c_void, context: *mut c_void);
    fn dispatch_source_set_event_handler_f(
        source: *mut c_void,
        handler: extern "C" fn(*mut c_void),
    );
    fn dispatch_source_get_data(source: *mut c_void) -> usize;
    fn dispatch_resume(object: *mut c_void);
}

/// Latest event-driven values (`None` = not received / not available).
#[derive(Default, Clone)]
pub struct State {
    pub thermal: Option<String>,
    pub battery: Option<Option<Battery>>,
    pub pressure: Option<i32>,
}

pub static STATE: Mutex<State> = Mutex::new(State {
    thermal: None,
    battery: None,
    pressure: None,
});
/// Which sources are live; the sampler keeps polling the others.
pub static THERMAL_LIVE: AtomicBool = AtomicBool::new(false);
pub static POWER_LIVE: AtomicBool = AtomicBool::new(false);
pub static PRESSURE_LIVE: AtomicBool = AtomicBool::new(false);

static SHARED: Mutex<Option<Arc<Mutex<Metrics>>>> = Mutex::new(None);

/// OSThermalPressureLevel -> label (the notify state of `com.apple.system.thermalpressurelevel`).
pub fn thermal_label(level: u64) -> String {
    match level {
        0 => "Nominal",
        1 => "Moderate",
        2 => "Heavy",
        3 => "Trapping",
        4 => "Sleeping",
        _ => "?",
    }
    .into()
}

/// dispatch memory-pressure flags -> kern.memorystatus_vm_pressure_level (1, 2, 4).
pub fn pressure_level(flags: usize) -> Option<i32> {
    if flags & DISPATCH_MEMORYPRESSURE_CRITICAL != 0 {
        Some(4)
    } else if flags & DISPATCH_MEMORYPRESSURE_WARN != 0 {
        Some(2)
    } else if flags & DISPATCH_MEMORYPRESSURE_NORMAL != 0 {
        Some(1)
    } else {
        None
    }
}

/// Store a change and show it right away (without waiting for the next sample).
fn publish(f: impl Fn(&mut State)) {
    let st = {
        let mut s = STATE.lock().unwrap();
        f(&mut s);
        s.clone()
    };
    if let Some(shared) = SHARED.lock().unwrap().as_ref() {
        apply(&st, &mut shared.lock().unwrap());
    }
}

/// Copy event values into a metrics snapshot.
pub fn apply(st: &State, m: &mut Metrics) {
    if let Some(t) = &st.thermal {
        m.thermal = t.clone();
    }
    if let Some(b) = &st.battery {
        m.battery = b.clone();
    }
    if let Some(p) = st.pressure {
        m.pressure = p;
    }
}

fn thermal_state(token: c_int) -> Option<String> {
    let mut v = 0u64;
    (unsafe { notify_get_state(token, &mut v) } == NOTIFY_STATUS_OK).then(|| thermal_label(v))
}

/// Register notify(3) names on one shared descriptor; returns (fd, [(token, name)]).
fn register(names: &[&'static str]) -> Option<(c_int, Vec<(c_int, &'static str)>)> {
    // libnotify's first registrations race when made from two threads at once (seen in
    // parallel tests: one of them fails); serialise them.
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut fd: c_int = -1;
    let mut toks = Vec::new();
    for name in names {
        let c = CString::new(*name).ok()?;
        let mut tok: c_int = 0;
        let flags = if fd >= 0 { NOTIFY_REUSE } else { 0 };
        if unsafe { notify_register_file_descriptor(c.as_ptr(), &mut fd, flags, &mut tok) }
            == NOTIFY_STATUS_OK
        {
            toks.push((tok, *name));
        }
    }
    (fd >= 0 && !toks.is_empty()).then_some((fd, toks))
}

fn notify_thread() {
    let Some((fd, toks)) = register(&[THERMAL, POWER, POWER_SOURCE, POWER_PERCENT]) else {
        return;
    };
    // the descriptor delivers tokens; the thermal *value* is read with a check token
    let mut check: c_int = 0;
    let thermal_ok = CString::new(THERMAL)
        .map(|c| unsafe { notify_register_check(c.as_ptr(), &mut check) } == NOTIFY_STATUS_OK)
        .unwrap_or(false);
    if thermal_ok && toks.iter().any(|t| t.1 == THERMAL) {
        let now = thermal_state(check);
        publish(|s| s.thermal = now.clone());
        THERMAL_LIVE.store(true, Ordering::Relaxed);
    }
    if toks.iter().any(|t| t.1.starts_with(POWER)) {
        let b = metrics::read_battery();
        publish(|s| s.battery = Some(b.clone()));
        POWER_LIVE.store(true, Ordering::Relaxed);
    }
    let mut buf = [0u8; 4];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut c_void, 4) };
        if n != 4 {
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            // descriptor gone: fall back to polling
            THERMAL_LIVE.store(false, Ordering::Relaxed);
            POWER_LIVE.store(false, Ordering::Relaxed);
            return;
        }
        let tok = i32::from_be_bytes(buf);
        match toks.iter().find(|t| t.0 == tok).map(|t| t.1) {
            Some(THERMAL) if thermal_ok => {
                let now = thermal_state(check);
                publish(|s| s.thermal = now.clone());
            }
            Some(_) => {
                // power events come in bursts (source + percent + any): coalesce them
                std::thread::sleep(std::time::Duration::from_millis(200));
                let b = metrics::read_battery();
                publish(|s| s.battery = Some(b.clone()));
            }
            None => {}
        }
    }
}

extern "C" fn on_memory_pressure(ctx: *mut c_void) {
    let flags = unsafe { dispatch_source_get_data(ctx) };
    if let Some(level) = pressure_level(flags) {
        publish(|s| s.pressure = Some(level));
    }
}

fn start_memory_pressure() {
    unsafe {
        let kind = &raw const _dispatch_source_type_memorypressure as *const c_void;
        let q = dispatch_get_global_queue(0, 0);
        let src = dispatch_source_create(
            kind,
            0,
            DISPATCH_MEMORYPRESSURE_NORMAL
                | DISPATCH_MEMORYPRESSURE_WARN
                | DISPATCH_MEMORYPRESSURE_CRITICAL,
            q,
        );
        if src.is_null() {
            return;
        }
        // the handler gets the source itself as context; the source lives for the whole run
        dispatch_set_context(src, src);
        dispatch_source_set_event_handler_f(src, on_memory_pressure);
        dispatch_resume(src);
    }
    PRESSURE_LIVE.store(true, Ordering::Relaxed);
}

/// Start listening. Values also go straight into `shared` when they change.
pub fn start(shared: Arc<Mutex<Metrics>>) {
    *SHARED.lock().unwrap() = Some(shared);
    start_memory_pressure();
    std::thread::Builder::new()
        .name("events".into())
        .spawn(notify_thread)
        .ok();
}

/// Names the sources that are event-driven right now, for the UI.
pub fn live_summary() -> String {
    let mut v = Vec::new();
    if THERMAL_LIVE.load(Ordering::Relaxed) {
        v.push("thermal");
    }
    if POWER_LIVE.load(Ordering::Relaxed) {
        v.push("power");
    }
    if PRESSURE_LIVE.load(Ordering::Relaxed) {
        v.push("memory pressure");
    }
    v.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_levels() {
        assert_eq!(thermal_label(0), "Nominal");
        assert_eq!(thermal_label(2), "Heavy");
        assert_eq!(pressure_level(DISPATCH_MEMORYPRESSURE_WARN), Some(2));
        assert_eq!(
            pressure_level(DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL),
            Some(4)
        );
        assert_eq!(pressure_level(0), None);
    }

    /// Read-only: registers for notifications and reads the current thermal level.
    #[test]
    fn notify_registration_works() {
        let (fd, toks) = register(&[THERMAL, POWER]).expect("notify registration");
        assert!(fd >= 0);
        assert_eq!(toks.len(), 2);
        let c = CString::new(THERMAL).unwrap();
        let mut check = 0;
        assert_eq!(
            unsafe { notify_register_check(c.as_ptr(), &mut check) },
            NOTIFY_STATUS_OK
        );
        assert_ne!(thermal_state(check).as_deref(), Some("?"));
        unsafe { libc::close(fd) };
    }
    /// A post on a (private, test-only) name arrives on the descriptor as its token.
    #[test]
    fn notify_post_reaches_descriptor() {
        let name = format!("dev.mac-doctor.test.{}", std::process::id());
        let leaked: &'static str = Box::leak(name.into_boxed_str());
        let (fd, toks) = register(&[leaked]).expect("register");
        let c = CString::new(leaked).unwrap();
        assert_eq!(unsafe { notify_post(c.as_ptr()) }, NOTIFY_STATUS_OK);
        let mut buf = [0u8; 4];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut c_void, 4) };
        assert_eq!(n, 4);
        assert_eq!(i32::from_be_bytes(buf), toks[0].0);
        unsafe { libc::close(fd) };
    }
}
