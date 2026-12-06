//! Sound in, bars out: PipeWire capture, or raw PCM from a pipe in tests,
//! through cava's analysis run in process

use crate::capture::{self, Capture, Queue};
use cavawall::app_config::Config;
use cavawall::cava::{Engine, Layout, Settings};
use std::cell::RefCell;
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

/// `general.channels` and `general.mono_option`, read as cava reads them
pub fn layout(channels: Option<&str>, mono_option: Option<&str>) -> Layout {
    match (channels, mono_option) {
        (Some("mono"), Some("left")) => Layout::Left,
        (Some("mono"), Some("right")) => Layout::Right,
        (Some("mono"), _) => Layout::Average,
        _ => Layout::Stereo,
    }
}

/// The cava keys of `[general]` and `[smoothing]`, with cava's defaults and
/// cava's own scaling: sensitivity is a whole percentage, noise reduction a
/// percentage of 1
pub fn settings(config: &Config, framerate: u32, bars: u32) -> Settings {
    let (g, s) = (&config.general, &config.smoothing);
    Settings {
        rate: capture::RATE,
        framerate,
        bars: bars as usize,
        layout: layout(g.channels.as_deref(), g.mono_option.as_deref()),
        autosens: g.autosens.unwrap_or(true),
        sens: f64::from((g.sensitivity.unwrap_or(100.0) as i32).max(1)) / 100.0,
        noise_reduction: (f64::from(s.noise_reduction.unwrap_or(77.0)) / 100.0).clamp(0.0, 1.0),
        monstercat: f64::from(s.monstercat.unwrap_or(0.0)),
        waves: s.waves.unwrap_or(0) > 0,
        sleep_timer: g.sleep_timer.unwrap_or(0),
        ..Settings::default()
    }
}

/// Where samples come from
enum Source {
    PipeWire(Capture),
    /// `CAVAWALL_PCM`: interleaved stereo s16le at the capture rate. Opened
    /// for writing too, so a writer coming and going never reads as an end
    Pipe { file: std::fs::File, carry: Vec<u8> },
}

pub struct Audio {
    source: Source,
    queue: Rc<RefCell<Queue>>,
    /// One analysis per bar count asked for, each with its whole frame; the
    /// bars drawn are the frame's start. All run at one rate, so the samples
    /// one takes are the samples every one takes
    engines: Vec<(Engine, Box<[u8]>)>,
    /// The owner wants sound: false while nothing is shown
    active: bool,
    /// Capture is running: while active and awake, and asleep only while
    /// sound can come, so silence never wakes this process
    capturing: bool,
}

impl Audio {
    /// One engine per entry of `settings`, which is never empty and shares
    /// one rate and frame rate
    pub fn new(settings: &[Settings], source: Option<&str>) -> Result<Self, String> {
        let first = settings.first().ok_or("no analysis asked for")?;
        let queue = Rc::new(RefCell::new(Queue::new(Engine::PENDING_CAP)));
        let source = match std::env::var_os("CAVAWALL_PCM") {
            Some(path) => {
                use std::os::unix::fs::OpenOptionsExt;
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open(&path)
                    .map_err(|e| format!("CAVAWALL_PCM {}: {e}", path.display()))?;
                Source::Pipe { file, carry: Vec::with_capacity(4) }
            }
            // A quantum of about a frame: PipeWire wakes us about as often as
            // the frames do, and no more
            None => Source::PipeWire(Capture::new(source, first.rate / first.framerate.max(1), Rc::clone(&queue))?),
        };
        Self::with(settings, source, queue)
    }

    fn with(settings: &[Settings], source: Source, queue: Rc<RefCell<Queue>>) -> Result<Self, String> {
        let engines = settings
            .iter()
            .map(|s| {
                let engine = Engine::new(*s).map_err(|e| format!("cannot start the analysis: {e}"))?;
                let frame = vec![0u8; engine.bars() * 2].into_boxed_slice();
                Ok((engine, frame))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self { source, queue, engines, active: true, capturing: true })
    }

    /// A descriptor for the event loop: readable means `dispatch` has work
    pub fn fd(&self) -> std::io::Result<OwnedFd> {
        match &self.source {
            Source::PipeWire(c) => c.fd(),
            Source::Pipe { file, .. } => file.as_fd().try_clone_to_owned(),
        }
    }

    /// Take what the source has ready, without blocking. True when it
    /// brought sound; asleep, only sound that is not silence, which is
    /// dropped as it comes
    ///
    /// # Errors
    /// The stream failed
    pub fn dispatch(&mut self) -> Result<bool, String> {
        let before = self.queue.borrow().arrived;
        match &mut self.source {
            Source::PipeWire(c) => c.dispatch(),
            Source::Pipe { file, carry } => {
                let mut buf = [0u8; 16_384];
                loop {
                    let at = carry.len();
                    buf[..at].copy_from_slice(carry);
                    let n = match file.read(&mut buf[at..]) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    let end = at + n;
                    let whole = end - end % 4;
                    self.queue.borrow_mut().push(&buf[..whole]);
                    carry.clear();
                    carry.extend_from_slice(&buf[whole..end]);
                }
            }
        }
        let mut q = self.queue.borrow_mut();
        if let Some(e) = q.error.take() {
            return Err(format!("PipeWire stream failed: {e}"));
        }
        let brought = q.arrived != before;
        if !self.asleep() {
            return Ok(brought);
        }
        let sound = q.frames.iter().any(|f| *f != [0, 0]);
        if !sound {
            q.frames.clear();
        }
        drop(q);
        // A stream starting or stopping arrives here as well
        self.follow();
        Ok(sound)
    }

    /// Every engine's next frame, from the audio taken since the last, as
    /// cava would write it; `frame` reads them. False while the sleep timer
    /// has it asleep
    pub fn tick(&mut self) -> Result<bool, String> {
        let silent = {
            let mut q = self.queue.borrow_mut();
            if let Some(e) = q.error.take() {
                return Err(format!("PipeWire stream failed: {e}"));
            }
            q.frames.iter().all(|f| *f == [0, 0])
        };
        let mut asleep = false;
        for (engine, _) in &mut self.engines {
            asleep = engine.sleeps(silent);
        }
        self.follow();
        if asleep {
            self.queue.borrow_mut().frames.clear();
            return Ok(false);
        }
        let mut q = self.queue.borrow_mut();
        let take = self.engines[0].0.take(q.frames.len());
        for (engine, frame) in &mut self.engines {
            engine.frame(&q.frames[..take], frame);
        }
        q.frames.drain(..take);
        Ok(true)
    }

    /// Engine `i`'s newest frame, two bytes a bar
    pub fn frame(&self, i: usize) -> &[u8] {
        &self.engines[i].1
    }

    /// The sleep timer has run out: frames wait for sound
    pub fn asleep(&self) -> bool {
        self.engines.first().is_some_and(|(e, _)| e.asleep())
    }

    /// Stop or resume capture, for a hidden or shown visualiser. What was
    /// queued either side of the pause is stale by the time frames resume
    pub fn set_active(&mut self, active: bool) {
        if active != self.active {
            self.queue.borrow_mut().frames.clear();
            if let Source::Pipe { carry, .. } = &mut self.source {
                carry.clear();
            }
        }
        self.active = active;
        self.follow();
    }

    /// Whether capture runs right now
    pub const fn capturing(&self) -> bool {
        self.capturing
    }

    /// Capture runs while wanted and awake, and asleep only while a stream
    /// plays that could wake it
    fn follow(&mut self) {
        let on = self.active
            && (!self.asleep()
                || match &self.source {
                    Source::PipeWire(c) => c.may_hear(),
                    Source::Pipe { .. } => true,
                });
        if on != self.capturing {
            if let Source::PipeWire(c) = &self.source {
                c.set_active(on);
            }
            self.capturing = on;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::FromRawFd;

    /// Audio fed from a pipe, asleep after a second of silence at 10 fps,
    /// and the pipe's writing end
    fn asleep() -> (Audio, std::fs::File) {
        let mut fds = [0; 2];
        // SAFETY: two ints for pipe2 to fill
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) }, 0);
        // SAFETY: fresh descriptors, each owned once
        let (read, mut write) = unsafe { (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) };
        let settings = Settings { bars: 8, framerate: 10, sleep_timer: 1, ..Settings::default() };
        let queue = Rc::new(RefCell::new(Queue::new(Engine::PENDING_CAP)));
        let mut audio = Audio::with(&[settings], Source::Pipe { file: read, carry: Vec::new() }, queue).unwrap();
        for _ in 0..12 {
            write.write_all(&[0u8; 4 * 480]).unwrap();
            audio.dispatch().unwrap();
            audio.tick().unwrap();
        }
        assert!(audio.asleep());
        (audio, write)
    }

    fn loud() -> Vec<u8> {
        (0..480i16).flat_map(|i| ((i % 40 - 20) * 800).to_le_bytes().repeat(2)).collect()
    }

    #[test]
    fn asleep_silence_is_dropped_and_sound_wakes_at_once() {
        let (mut audio, mut write) = asleep();
        write.write_all(&[0u8; 4 * 480]).unwrap();
        assert_eq!(audio.dispatch(), Ok(false), "silence brings no frame");
        assert!(audio.queue.borrow().frames.is_empty(), "nor is it kept");
        write.write_all(&loud()).unwrap();
        assert_eq!(audio.dispatch(), Ok(true), "the first sound is a frame at once");
        assert_eq!(audio.tick(), Ok(true), "and wakes the analysis");
        assert!(!audio.asleep());
    }

    /// Two bar counts from one capture: each engine its own frame of the
    /// same sound
    #[test]
    fn one_capture_feeds_every_bar_count() {
        let mut fds = [0; 2];
        // SAFETY: two ints for pipe2 to fill
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) }, 0);
        // SAFETY: fresh descriptors, each owned once
        let (read, mut write) = unsafe { (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) };
        let at = |bars| Settings { bars, framerate: 10, ..Settings::default() };
        let queue = Rc::new(RefCell::new(Queue::new(Engine::PENDING_CAP)));
        let mut audio = Audio::with(&[at(8), at(20)], Source::Pipe { file: read, carry: Vec::new() }, queue).unwrap();
        for _ in 0..10 {
            write.write_all(&loud()).unwrap();
            audio.dispatch().unwrap();
            assert_eq!(audio.tick(), Ok(true));
        }
        assert_eq!((audio.frame(0).len(), audio.frame(1).len()), (16, 40));
        assert!(audio.frame(0).iter().any(|b| *b != 0) && audio.frame(1).iter().any(|b| *b != 0), "both hear it");
    }

    #[test]
    fn a_hidden_visualiser_does_not_listen_in_its_sleep() {
        let (mut audio, mut write) = asleep();
        assert!(audio.capturing(), "a pipe can always bring sound");
        audio.set_active(false);
        write.write_all(&loud()).unwrap();
        audio.dispatch().unwrap();
        assert!(!audio.capturing());
        audio.set_active(true);
        assert!(audio.capturing());
        assert!(audio.queue.borrow().frames.is_empty(), "what came in during the pause is dropped");
    }

    #[test]
    fn layout_reads_channels_as_cava_does() {
        assert_eq!(layout(None, None), Layout::Stereo, "cava's default");
        assert_eq!(layout(Some("stereo"), Some("left")), Layout::Stereo);
        assert_eq!(layout(Some("mono"), None), Layout::Average);
        assert_eq!(layout(Some("mono"), Some("right")), Layout::Right);
    }
}
