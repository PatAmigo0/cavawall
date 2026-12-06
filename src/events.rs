//! The loop an instance sleeps in: one epoll set over its descriptors, and a
//! wait that is one syscall, with no timer descriptor and nothing re-armed per
//! wakeup. Frames ride on the audio that arrives near when they are due, and
//! the compositor's events are read with each frame

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};
use wayland_client::backend::{ReadEventsGuard, WaylandError};
use wayland_client::EventQueue;

/// What a ready descriptor is
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Wayland,
    Audio,
    Control,
    Watch,
    Hypr,
    HyprQuery,
    Wake,
    Plugin,
}

/// The sources one wait found ready, a bit each
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ready(u32);

// The last source's bit must fit; a source added after Plugin moves this
const _: () = assert!((Source::Plugin as u32) < u32::BITS, "a Source past bit 31 does not fit in Ready");

impl Ready {
    pub const fn has(self, source: Source) -> bool {
        self.0 & 1 << source as u32 != 0
    }
}

/// An epoll set whose events name their `Source`
pub struct Poll {
    fd: OwnedFd,
    ready: [libc::epoll_event; 8],
}

impl Poll {
    /// # Errors
    /// The kernel refused an epoll instance
    pub fn new() -> io::Result<Self> {
        // SAFETY: no pointers; the result is checked
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor nothing else owns
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { fd, ready: [libc::epoll_event { events: 0, u64: 0 }; 8] })
    }

    fn ctl(&self, op: libc::c_int, fd: BorrowedFd<'_>, events: libc::c_int, source: Source) -> io::Result<()> {
        let mut event = libc::epoll_event { events: events.cast_unsigned(), u64: source as u64 };
        // SAFETY: both descriptors are open, and the event outlives the call
        if unsafe { libc::epoll_ctl(self.fd.as_raw_fd(), op, fd.as_raw_fd(), &raw mut event) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Wake whenever `fd` has input
    ///
    /// # Errors
    /// `fd` cannot be watched
    pub fn add(&self, fd: BorrowedFd<'_>, source: Source) -> io::Result<()> {
        self.ctl(libc::EPOLL_CTL_ADD, fd, libc::EPOLLIN, source)
    }

    /// Wake for `fd` once at most, and again only after `arm`
    ///
    /// # Errors
    /// `fd` cannot be watched
    pub fn add_once(&self, fd: BorrowedFd<'_>, source: Source) -> io::Result<()> {
        self.ctl(libc::EPOLL_CTL_ADD, fd, libc::EPOLLIN | libc::EPOLLONESHOT, source)
    }

    /// Let the next input on a `add_once` descriptor wake the loop, or not.
    /// A hangup wakes it either way
    ///
    /// # Errors
    /// `fd` is not in the set
    pub fn arm(&self, fd: BorrowedFd<'_>, source: Source, on: bool) -> io::Result<()> {
        let events = if on { libc::EPOLLIN | libc::EPOLLONESHOT } else { libc::EPOLLONESHOT };
        self.ctl(libc::EPOLL_CTL_MOD, fd, events, source)
    }

    /// Stop watching `fd`, before it closes
    pub fn remove(&self, fd: BorrowedFd<'_>) {
        let _ = self.ctl(libc::EPOLL_CTL_DEL, fd, 0, Source::Wake);
    }

    /// Sleep until a source is ready or `deadline` passes; None waits for a
    /// source. A signal ends the wait with nothing ready
    ///
    /// # Errors
    /// The wait itself failed
    pub fn wait(&mut self, deadline: Option<Instant>) -> io::Result<Ready> {
        // Rounded up: woken before the deadline, the loop would only sleep again
        let timeout = deadline.map_or(-1, |d| {
            let ms = d.saturating_duration_since(Instant::now()).as_micros().div_ceil(1_000);
            i32::try_from(ms).unwrap_or(i32::MAX)
        });
        let len = self.ready.len() as libc::c_int;
        // SAFETY: the buffer is writable for the length given
        let n = unsafe { libc::epoll_wait(self.fd.as_raw_fd(), self.ready.as_mut_ptr(), len, timeout) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(Ready::default()) } else { Err(e) };
        }
        Ok(self.ready[..n.unsigned_abs() as usize].iter().fold(Ready::default(), |r, e| {
            let source = e.u64;
            Ready(r.0 | 1u32.checked_shl(u32::try_from(source).unwrap_or(u32::MAX)).unwrap_or(0))
        }))
    }
}

/// Take in what the compositor has sent, without waiting, and hand it to
/// `state`
///
/// # Errors
/// The connection failed
pub fn sync<D>(queue: &mut EventQueue<D>, state: &mut D) -> Result<(), String> {
    loop {
        queue.dispatch_pending(state).map_err(|e| e.to_string())?;
        // None: events are queued already, from a read made elsewhere
        let Some(guard) = queue.prepare_read() else { continue };
        read(guard)?;
        queue.dispatch_pending(state).map_err(|e| e.to_string())?;
        return Ok(());
    }
}

/// Read once from the socket a guard was prepared for. Nothing to read is
/// not an error
///
/// # Errors
/// The connection failed
pub fn read(guard: ReadEventsGuard) -> Result<(), String> {
    match guard.read() {
        Err(WaylandError::Io(e)) if e.kind() != io::ErrorKind::WouldBlock => Err(e.to_string()),
        Err(e @ WaylandError::Protocol(_)) => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// Send what is queued for the compositor. Full socket buffers wait for the
/// next flush
///
/// # Errors
/// The connection failed
pub fn flush<D>(queue: &EventQueue<D>) -> Result<(), String> {
    match queue.flush() {
        Err(WaylandError::Io(e)) if e.kind() != io::ErrorKind::WouldBlock => Err(e.to_string()),
        Err(e @ WaylandError::Protocol(_)) => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// When frames are made: exactly the configured rate, each due a period
/// after the last was due. A buffer that lands within `RIDE` of a due frame
/// makes it on arrival, sharing the wakeup and holding the newest sound; the
/// rest come on the timer
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    pub period: Duration,
    /// When the next frame is due
    due: Instant,
}

/// How early, as a share of the period, a buffer may bring its frame
const RIDE: u32 = 4;

impl Clock {
    pub fn new(framerate: u32, now: Instant) -> Self {
        let period = Duration::from_secs_f64(1.0 / f64::from(framerate.max(1)));
        Self { period, due: now + period }
    }

    /// A buffer arriving at `now` carries the frame
    pub fn rides(&self, now: Instant) -> bool {
        now + self.period / RIDE >= self.due
    }

    /// With no buffer to ride on, the frame is made at this
    pub const fn deadline(&self) -> Instant {
        self.due
    }

    /// A frame was made at `now`; the next is due a period after this one
    /// was. Fallen a whole period behind, as after sleep, the schedule starts
    /// over from `now` rather than catch up
    pub fn made(&mut self, now: Instant) {
        self.due = if self.due + self.period < now { now + self.period } else { self.due + self.period };
    }

    /// The next frame a period from `now`, as after a pause
    pub fn restart(&mut self, now: Instant) {
        self.due = now + self.period;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames made over `seconds` with a buffer every `buffer`, or none,
    /// and the gaps between them
    fn run(framerate: u32, buffer: Option<Duration>, seconds: u32) -> Vec<Duration> {
        let start = Instant::now();
        let mut clock = Clock::new(framerate, start);
        let mut made = vec![start];
        let mut next_buffer = buffer.map(|b| start + b);
        let end = start + Duration::from_secs(seconds.into());
        loop {
            let deadline = clock.deadline();
            let now = next_buffer.map_or(deadline, |b| b.min(deadline));
            if now > end {
                break;
            }
            if next_buffer == Some(now) {
                next_buffer = Some(now + buffer.unwrap());
                if !clock.rides(now) {
                    continue;
                }
            }
            clock.made(now);
            made.push(now);
        }
        made.windows(2).map(|w| w[1] - w[0]).collect()
    }

    fn rate(gaps: &[Duration]) -> f64 {
        gaps.len() as f64 / gaps.iter().sum::<Duration>().as_secs_f64()
    }

    /// 45 fps on 1024-frame buffers at 48 kHz, 46.9 a second: still 45,
    /// and no gap off the period by more than the ride
    #[test]
    fn the_configured_rate_holds_on_any_buffers() {
        for (fps, buffer) in [(45, Some(Duration::from_nanos(21_333_333))), (45, Some(Duration::from_nanos(10_666_667))), (60, Some(Duration::from_nanos(21_333_333))), (30, None)] {
            let gaps = run(fps, buffer, 20);
            let period = Duration::from_secs_f64(1.0 / f64::from(fps));
            assert!((rate(&gaps) - f64::from(fps)).abs() < 0.05, "{fps} fps: {}", rate(&gaps));
            assert!(gaps[1..].iter().all(|g| g.abs_diff(period) <= period / RIDE), "{fps} fps: a gap off by more than the ride");
        }
    }

    /// Buffers that land near due frames carry them, so most need no timer
    #[test]
    fn buffers_near_a_due_frame_carry_it() {
        let start = Instant::now();
        let mut clock = Clock::new(45, start);
        assert!(!clock.rides(start + clock.period / 2), "too early");
        assert!(clock.rides(start + clock.period * 7 / 8), "within the ride");
        clock.made(start + clock.period);
        assert!(!clock.rides(start + clock.period + clock.period / 2));
    }

    /// After a long stall the next frame is a period away, not a burst of
    /// catching up
    #[test]
    fn a_stall_does_not_burst() {
        let start = Instant::now();
        let mut clock = Clock::new(45, start);
        let now = start + Duration::from_secs(3);
        clock.made(now);
        assert!(!clock.rides(now + clock.period / 2), "the next frame waits a period");
        assert!(clock.rides(now + clock.period));
    }

    #[test]
    fn a_wait_names_what_is_ready() {
        let mut poll = Poll::new().unwrap();
        let (a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
        poll.add_once(std::os::fd::AsFd::as_fd(&a), Source::Wayland).unwrap();
        let soon = Some(Instant::now() + Duration::from_millis(5));
        assert_eq!(poll.wait(soon).unwrap(), Ready::default(), "nothing to read yet");
        std::io::Write::write_all(&mut b, b"x").unwrap();
        let ready = poll.wait(soon).unwrap();
        assert!(ready.has(Source::Wayland) && !ready.has(Source::Audio));
        assert_eq!(poll.wait(soon).unwrap(), Ready::default(), "once, until armed again");
        poll.arm(std::os::fd::AsFd::as_fd(&a), Source::Wayland, true).unwrap();
        assert!(poll.wait(soon).unwrap().has(Source::Wayland), "armed, the unread byte wakes it");
    }
}
