//! A log file for the times nobody is watching stderr
//!
//! The session's instance is started by a launcher with no terminal, so a
//! message printed there is lost. Every line cavawall prints also lands in
//! `$XDG_STATE_HOME/cavawall/cavawall.log`, and the reason the last instance
//! stopped - a stop, a signal, a fatal error, a panic, a crash - in
//! `last-exit`. `cavawall log` reads both. Only rare events are written:
//! nothing here runs per frame

use std::fs::{self, OpenOptions};
use std::os::fd::IntoRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};

/// Past this the log is moved to `cavawall.log.1` at startup, so it holds
/// the current run and the previous stretch, never growing without bound
const ROTATE_AT: u64 = 256 * 1024;

/// The open log, as a raw descriptor so the fatal-signal handler can write to
/// it with nothing but write(2)
static FD: AtomicI32 = AtomicI32::new(-1);

/// Set once a panic has recorded itself: `panic = "abort"` follows every
/// panic with SIGABRT, whose bare "aborted" must not replace the message
static PANICKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `CAVAWALL_LOG_DIR` first: tests need a private log while still reading
/// the shell's state from `XDG_STATE_HOME`, so that one cannot be moved
pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("CAVAWALL_LOG_DIR") {
        return PathBuf::from(d);
    }
    // With no home, the runtime dir: private to the user, where /tmp is not
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("cavawall")
}

pub fn path() -> PathBuf {
    dir().join("cavawall.log")
}

pub fn last_exit_path() -> PathBuf {
    dir().join("last-exit")
}

/// Local wall-clock time, `2026-09-28 00:25:03`
fn now() -> String {
    // SAFETY: time and localtime_r only fill the structs they are handed
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&raw const t, &raw mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// Open the log for this run and record how a crash would end it. Called
/// once, first thing; a log that will not open costs the log, never the run
pub fn init() {
    prepare_crash_record();
    let dir = dir();
    let _ = fs::create_dir_all(&dir);
    let path = path();
    if fs::metadata(&path).is_ok_and(|m| m.len() > ROTATE_AT) {
        let _ = fs::rename(&path, dir.join("cavawall.log.1"));
    }
    // Never through a symlink: in a shared directory one could aim the log anywhere
    if let Ok(f) = OpenOptions::new().create(true).append(true).custom_flags(libc::O_NOFOLLOW).open(&path) {
        FD.store(f.into_raw_fd(), Ordering::Relaxed);
    }
    std::panic::set_hook(Box::new(|info| {
        let place = info.location().map_or_default(|l| format!(" at {}:{}", l.file(), l.line()));
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown".to_owned());
        let msg = format!("panic{place}: {what}");
        // First: an abort in what follows must not replace the message
        PANICKED.store(true, Ordering::Relaxed);
        say(&msg);
        exited(&msg);
        crate::notify::send(crate::app_config::NotifyEvent::Crash, &format!("crashed: {what}. `cavawall log` has the details"));
        // Said already, so the next start does not say it again
        exited(&format!("{msg} {REPORTED}"));
    }));
    for sig in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE, libc::SIGABRT] {
        // SAFETY: the handler does only async-signal-safe work
        unsafe { libc::signal(sig, on_fatal_signal as *const () as libc::sighandler_t) };
    }
}

/// One line to stderr and to the log
pub fn say(msg: &str) {
    eprintln!("cavawall: {msg}");
    let fd = FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let line = format!("{} [{}] {msg}\n", now(), std::process::id());
        // SAFETY: fd is the log, open for the life of the process
        unsafe { libc::write(fd, line.as_ptr().cast(), line.len()) };
    }
}

/// Why this instance stopped, for `cavawall log last-exit`. Overwrites
pub fn exited(reason: &str) {
    let line = format!("{} pid {}: {reason}\n", now(), std::process::id());
    write_last_exit(&line);
}

fn write_last_exit(text: &str) {
    use std::io::Write as _;
    let file = OpenOptions::new().write(true).create(true).truncate(true).custom_flags(libc::O_NOFOLLOW).open(last_exit_path());
    if let Ok(mut f) = file {
        let _ = f.write_all(text.as_bytes());
    }
}

/// Marks a last-exit line whose crash was reported already
const REPORTED: &str = "(reported)";

/// Whether a last-exit line records a crash: the signal handler's bare
/// `crashed:` line, or a reason after the time and pid that is a panic
fn is_crash(line: &str) -> bool {
    line.starts_with("crashed:") || line.split_once(": ").is_some_and(|(_, reason)| reason.starts_with("panic"))
}

/// How the previous instance ended, if that was a crash nobody reported: a
/// native crash cannot report itself, so the next start does
pub fn previous_crash() -> Option<String> {
    let text = fs::read_to_string(last_exit_path()).ok()?;
    let line = text.trim();
    if line.ends_with(REPORTED) || !is_crash(line) {
        return None;
    }
    // Once: a reload or the next start must not report it again
    write_last_exit(&format!("{line} {REPORTED}\n"));
    Some(line.to_owned())
}

/// Say it, record it as the reason, exit 1
pub fn fatal(msg: &str) -> ! {
    say(msg);
    exited(msg);
    crate::notify::send(crate::app_config::NotifyEvent::Error, msg);
    std::process::exit(1);
}

/// A crash in native code, a driver's included. Only write(2) and open(2)
/// here, both async-signal-safe; then the default action, so the core dump
/// and the exit status are what they would have been
extern "C" fn on_fatal_signal(sig: libc::c_int) {
    let msg: &[u8] = match sig {
        libc::SIGSEGV => b"crashed: SIGSEGV (invalid memory access)\n",
        libc::SIGBUS => b"crashed: SIGBUS (bad memory access)\n",
        libc::SIGILL => b"crashed: SIGILL (illegal instruction)\n",
        libc::SIGFPE => b"crashed: SIGFPE (arithmetic fault)\n",
        _ => b"crashed: SIGABRT (aborted)\n",
    };
    // SAFETY: async-signal-safe calls only
    unsafe {
        let fd = FD.load(Ordering::Relaxed);
        if fd >= 0 {
            libc::write(fd, msg.as_ptr().cast(), msg.len());
        }
        libc::write(2, b"cavawall: ".as_ptr().cast(), 10);
        libc::write(2, msg.as_ptr().cast(), msg.len());
        let mut path = [0u8; 4096];
        let after_panic = sig == libc::SIGABRT && PANICKED.load(Ordering::Relaxed);
        if let Some(p) = LAST_EXIT.get().filter(|_| !after_panic) {
            let n = p.len().min(path.len() - 1);
            path[..n].copy_from_slice(&p[..n]);
            let f = libc::open(path.as_ptr().cast(), libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW, 0o644);
            if f >= 0 {
                libc::write(f, msg.as_ptr().cast(), msg.len());
                libc::close(f);
            }
        }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// The last-exit path as bytes, resolved before any crash can need it: the
/// signal handler cannot allocate or read the environment
static LAST_EXIT: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

/// Resolve what the crash handler needs, while allocating is still allowed
pub fn prepare_crash_record() {
    let _ = LAST_EXIT.set(last_exit_path().into_os_string().into_encoded_bytes());
}

/// The last `n` lines of the log
///
/// # Errors
///
/// When the log cannot be read
pub fn tail(n: usize) -> std::io::Result<String> {
    Ok(last_lines(fs::read_to_string(path())?, n))
}

/// The last `n` lines of `text`, each ending in a newline, cut in place
fn last_lines(mut text: String, n: usize) -> String {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    // The newline before the last n lines; the final one ends the last line
    let body = &text[..text.len().saturating_sub(1)];
    let start = match n {
        0 => text.len(),
        _ => body.rmatch_indices('\n').nth(n - 1).map_or(0, |(i, _)| i + 1),
    };
    text.drain(..start);
    text
}

/// `say!` with format arguments
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => { $crate::log::say(&format!($($arg)*)) };
}

/// `fatal!` with format arguments
#[macro_export]
macro_rules! fatal {
    ($($arg:tt)*) => { $crate::log::fatal(&format!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tail_is_the_last_lines_whole() {
        assert_eq!(last_lines("a\nb\nc\n".to_owned(), 2), "b\nc\n");
        assert_eq!(last_lines("a\nb\nc".to_owned(), 1), "c\n", "a last line without its newline");
        assert_eq!(last_lines("a\nb\n".to_owned(), 5), "a\nb\n", "fewer lines than asked");
        assert_eq!(last_lines("a\n".to_owned(), 0), "");
        assert_eq!(last_lines(String::new(), 3), "");
    }

    /// Only a crash's own line counts, not a message that names a panic
    #[test]
    fn crashes_are_told_by_how_the_reason_starts() {
        assert!(is_crash("crashed: SIGSEGV (invalid memory access)"), "the signal handler's bare line");
        assert!(is_crash("2026-12-05 21:00:00 pid 12: panic at src/a.rs:1: boom"));
        assert!(!is_crash("2026-12-05 21:00:00 pid 12: cannot read /walls/panic.toml: No such file"));
        assert!(!is_crash("2026-12-05 21:00:00 pid 12: stopped: SIGTERM or SIGINT"));
    }
}
