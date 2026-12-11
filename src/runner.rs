//! Runs approved, non-sudo commands on a background thread and collects their output for the
//! in-app "Run" view, so the TUI never has to be suspended for them. sudo commands (and ones
//! that need a real tty) still go through `run_in_terminal`. Children run in their own session
//! without a controlling terminal, so nothing can read the keyboard behind the TUI.

use std::collections::VecDeque;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::util::Cmd;

/// Older lines are dropped past this (the view shows the tail anyway).
const MAX_LINES: usize = 5000;
/// A "line" without a newline (e.g. a progress bar without \r) is cut here.
const MAX_LINE_BYTES: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// `==> label`
    Head,
    /// `$ command`
    Cmd,
    Out,
    Err,
    /// exit status / summary: fine
    Ok,
    /// exit status / summary: failed or cancelled
    Bad,
}

#[derive(Default)]
pub struct State {
    lines: VecDeque<(Kind, String)>,
    /// lines dropped from the front, so a stream's open line keeps a stable absolute index
    dropped: usize,
    pub done: bool,
    pub failed: usize,
    pub cancelled: bool,
    /// command being run (1-based) / total
    pub current: usize,
    pub total: usize,
    pgid: Option<i32>,
}

impl State {
    pub fn lines(&self) -> &VecDeque<(Kind, String)> {
        &self.lines
    }

    fn push(&mut self, k: Kind, s: impl Into<String>) -> usize {
        self.lines.push_back((k, s.into()));
        if self.lines.len() > MAX_LINES {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.dropped + self.lines.len() - 1
    }

    fn set(&mut self, abs: usize, s: String) {
        if let Some(i) = abs.checked_sub(self.dropped)
            && let Some(l) = self.lines.get_mut(i)
        {
            l.1 = s;
        }
    }
}

pub struct Job {
    pub st: Mutex<State>,
    cancel: AtomicBool,
    pub started: Instant,
}

impl Job {
    pub fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_done(&self) -> bool {
        self.lock().done
    }

    /// First call: SIGTERM to the running command's process group and skip the rest.
    /// Later calls: SIGKILL.
    pub fn cancel(&self) {
        let again = self.cancel.swap(true, Ordering::SeqCst);
        let st = self.lock();
        if let Some(pg) = st.pgid {
            let sig = if again { libc::SIGKILL } else { libc::SIGTERM };
            unsafe {
                libc::kill(-pg, sig);
            }
        }
    }
}

/// Start running `cmds` one after another. Never for sudo commands (refused here as well).
pub fn spawn(cmds: Vec<Cmd>) -> Arc<Job> {
    let job = Arc::new(Job {
        st: Mutex::new(State {
            total: cmds.len(),
            ..Default::default()
        }),
        cancel: AtomicBool::new(false),
        started: Instant::now(),
    });
    let j = job.clone();
    std::thread::Builder::new()
        .name("runner".into())
        .spawn(move || {
            // mark done even if something below panics, so the view can be closed
            struct Done(Arc<Job>);
            impl Drop for Done {
                fn drop(&mut self) {
                    let mut st = self.0.lock();
                    st.done = true;
                    st.pgid = None;
                }
            }
            let _done = Done(j.clone());
            run_all(&j, &cmds);
        })
        .expect("spawn runner thread");
    job
}

fn run_all(job: &Job, cmds: &[Cmd]) {
    for (i, c) in cmds.iter().enumerate() {
        if job.cancel.load(Ordering::SeqCst) {
            break;
        }
        {
            let mut st = job.lock();
            st.current = i + 1;
            if i > 0 {
                st.push(Kind::Out, "");
            }
            st.push(Kind::Head, format!("==> {}", clean(&c.label)));
            st.push(Kind::Cmd, format!("$ {}", clean(&c.display())));
        }
        let res = if c.sudo {
            Err("not run: sudo commands run in the terminal".to_string())
        } else {
            run_one(job, c)
        };
        let mut st = job.lock();
        match res {
            Ok(None) => {
                st.push(Kind::Ok, "(done)");
            }
            Ok(Some(msg)) => {
                st.failed += 1;
                st.push(Kind::Bad, msg);
            }
            Err(e) => {
                st.failed += 1;
                st.push(Kind::Bad, e);
            }
        }
    }
    let mut st = job.lock();
    st.cancelled = job.cancel.load(Ordering::SeqCst);
    let secs = job.started.elapsed().as_secs_f64();
    st.push(Kind::Out, "");
    if st.cancelled {
        st.push(Kind::Bad, format!("Cancelled after {:.1}s.", secs));
    } else if st.failed > 0 {
        let msg = format!(
            "Finished in {:.1}s - {} of {} command(s) failed.",
            secs, st.failed, st.total
        );
        st.push(Kind::Bad, msg);
    } else {
        st.push(Kind::Ok, format!("Finished in {:.1}s.", secs));
    }
}

/// Ok(None) = success, Ok(Some(status)) = ran but failed, Err = could not start.
fn run_one(job: &Job, c: &Cmd) -> Result<Option<String>, String> {
    let argv = c.full_argv().ok_or("not run: program not found")?;
    let mut cmd = Command::new(&argv[0]);
    // New session, no controlling terminal: a tool that tries to prompt on /dev/tty (sudo
    // inside `brew upgrade`, git credentials...) fails at once instead of hanging behind the
    // TUI. Also its own process group, so Esc stops the command and everything it started.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd
        .args(&argv[1..])
        // run from HOME, not wherever mac-doctor was started (see run_in_terminal)
        .current_dir(&crate::safety::ctx().home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run: {}", e))?;
    {
        let mut st = job.lock();
        st.pgid = Some(child.id() as i32);
        // cancelled between the check in run_all and here
        if job.cancel.load(Ordering::SeqCst) {
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGTERM);
            }
        }
    }
    let out = child.stdout.take();
    let err = child.stderr.take();
    let status = std::thread::scope(|s| {
        if let Some(o) = out {
            s.spawn(move || pump(job, o, Kind::Out));
        }
        if let Some(e) = err {
            s.spawn(move || pump(job, e, Kind::Err));
        }
        child.wait()
    });
    job.lock().pgid = None;
    match status {
        Ok(s) if s.success() => Ok(None),
        Ok(s) => Ok(Some(match s.code() {
            Some(c) => format!("(exit status {})", c),
            None => "(stopped by a signal)".into(),
        })),
        Err(e) => Err(format!("wait failed: {}", e)),
    }
}

/// Copy a pipe into the job's lines. A partial line is shown as it arrives; `\r` rewrites
/// the current line (progress bars) instead of adding new ones.
fn pump(job: &Job, mut r: impl Read, kind: Kind) {
    let mut buf = [0u8; 4096];
    let mut cur: Vec<u8> = Vec::new();
    let mut open: Option<usize> = None;
    let mut cr = false;
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let mut st = job.lock();
        for &b in &buf[..n] {
            match b {
                b'\n' => {
                    let line = clean(&String::from_utf8_lossy(&cur));
                    match open.take() {
                        Some(i) => st.set(i, line),
                        None => {
                            st.push(kind, line);
                        }
                    }
                    cur.clear();
                    cr = false;
                }
                b'\r' => cr = true,
                _ => {
                    if cr {
                        cur.clear();
                        cr = false;
                    }
                    if cur.len() < MAX_LINE_BYTES {
                        cur.push(b);
                    }
                }
            }
        }
        if !cur.is_empty() {
            let line = clean(&String::from_utf8_lossy(&cur));
            match open {
                Some(i) => st.set(i, line),
                None => open = Some(st.push(kind, line)),
            }
        }
    }
    if !cur.is_empty() {
        let line = clean(&String::from_utf8_lossy(&cur));
        let mut st = job.lock();
        match open {
            Some(i) => st.set(i, line),
            None => {
                st.push(kind, line);
            }
        }
    }
}

/// Strip ANSI escape sequences (colours, cursor moves, OSC titles) and turn the remaining
/// control characters into something harmless for the TUI.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\x1b' => match it.next() {
                // CSI: parameters/intermediates up to a final byte @..~
                Some('[') => {
                    for c in it.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC / DCS / PM / APC: up to BEL or ST (ESC \)
                Some(']' | 'P' | '^' | '_') => {
                    while let Some(c) = it.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' {
                            if it.peek() == Some(&'\\') {
                                it.next();
                            }
                            break;
                        }
                    }
                }
                // two-byte escapes (ESC 7, ESC =, ...)
                _ => {}
            },
            '\t' => out.push_str("    "),
            '\x08' => {
                out.pop();
            }
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_escapes() {
        assert_eq!(clean("\x1b[1;32mok\x1b[0m done"), "ok done");
        assert_eq!(clean("\x1b]0;title\x07x"), "x");
        assert_eq!(clean("\x1b]8;;http://a\x1b\\link"), "link");
        assert_eq!(clean("a\tb"), "a    b");
        assert_eq!(clean("ab\x08c\x00"), "ac");
        assert_eq!(clean("ไทย"), "ไทย");
    }

    fn wait(job: &Job) {
        let t = Instant::now();
        while !job.is_done() {
            assert!(t.elapsed().as_secs() < 10, "runner did not finish");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn text(job: &Job) -> Vec<(Kind, String)> {
        job.lock().lines().iter().cloned().collect()
    }

    #[test]
    fn runs_and_captures() {
        let job = spawn(vec![
            Cmd::sh("one", "echo hello; echo oops >&2", false),
            Cmd::sh("two", "printf 'a\\rb\\n'; exit 3", false),
        ]);
        wait(&job);
        let l = text(&job);
        assert!(l.contains(&(Kind::Head, "==> one".into())));
        assert!(l.contains(&(Kind::Out, "hello".into())));
        assert!(l.contains(&(Kind::Err, "oops".into())));
        // \r rewrote the line
        assert!(l.contains(&(Kind::Out, "b".into())));
        assert!(!l.iter().any(|(_, s)| s == "a"));
        assert!(l.contains(&(Kind::Bad, "(exit status 3)".into())));
        let st = job.lock();
        assert_eq!((st.failed, st.cancelled, st.total), (1, false, 2));
    }

    #[test]
    fn no_controlling_tty() {
        // a prompt on /dev/tty must fail, not hang behind the TUI
        let job = spawn(vec![Cmd::sh("tty", "exec 3</dev/tty", false)]);
        wait(&job);
        assert_eq!(job.lock().failed, 1);
    }

    #[test]
    fn refuses_sudo() {
        let job = spawn(vec![Cmd::new("x", &["true"], true)]);
        wait(&job);
        assert_eq!(job.lock().failed, 1);
    }

    #[test]
    fn cancel_stops_and_skips_rest() {
        let job = spawn(vec![
            Cmd::sh("slow", "sleep 30", false),
            Cmd::sh("never", "echo never", false),
        ]);
        let t = Instant::now();
        while job.lock().pgid.is_none() {
            assert!(t.elapsed().as_secs() < 5);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        job.cancel();
        wait(&job);
        assert!(t.elapsed().as_secs() < 10);
        let st = job.lock();
        assert!(st.cancelled);
        assert!(!st.lines().iter().any(|(_, s)| s.contains("never")));
    }
}
