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

/// Frames heard per second while asleep. The first buffer after capture
/// resumes can be stale silence, so one buffer is not enough to judge by
const LISTEN: usize = 4_096;

pub struct Audio {
    source: Source,
    queue: Rc<RefCell<Queue>>,
    engine: Engine,
    /// The engine's whole frame; the bars drawn are its start
    frame: Box<[u8]>,
    /// Capture is running. Asleep, it runs once a second for `LISTEN` frames:
    /// enough to hear the sound that wakes it, without the sound server
    /// waking this process for every buffer of silence
    capturing: bool,
}

impl Audio {
    pub fn new(settings: Settings, source: Option<&str>) -> Result<Self, String> {
        let engine = Engine::new(settings).map_err(|e| format!("cannot start the analysis: {e}"))?;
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
            None => Source::PipeWire(Capture::new(source, settings.rate / settings.framerate.max(1), Rc::clone(&queue))?),
        };
        let frame = vec![0u8; engine.bars() * 2].into_boxed_slice();
        Ok(Self { source, queue, engine, frame, capturing: true })
    }

    /// A descriptor for the event loop: readable means `dispatch` has work
    pub fn fd(&self) -> std::io::Result<OwnedFd> {
        match &self.source {
            Source::PipeWire(c) => c.fd(),
            Source::Pipe { file, .. } => file.as_fd().try_clone_to_owned(),
        }
    }

    /// Take what the source has ready, without blocking, and say how long
    /// it lasts
    pub fn dispatch(&mut self) -> std::time::Duration {
        let before = self.queue.borrow().arrived;
        match &mut self.source {
            Source::PipeWire(c) => {
                c.dispatch();
                if self.engine.asleep() && self.capturing && self.queue.borrow().frames.len() >= LISTEN {
                    self.capture(false);
                }
            }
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
        let frames = self.queue.borrow().arrived - before;
        std::time::Duration::from_secs_f64(frames as f64 / f64::from(capture::RATE))
    }

    /// The next frame into `out`, from the audio taken since the last, as
    /// cava would write it. False while the sleep timer has it asleep
    pub fn tick(&mut self, out: &mut [u8]) -> Result<bool, String> {
        let silent = {
            let mut q = self.queue.borrow_mut();
            if let Some(e) = q.error.take() {
                return Err(format!("PipeWire stream failed: {e}"));
            }
            q.frames.iter().all(|f| *f == [0, 0])
        };
        // Asleep, what came in was silent: listen for the next buffer
        if self.engine.sleeps(silent) {
            self.queue.borrow_mut().frames.clear();
            self.capture(true);
            return Ok(false);
        }
        self.capture(true);
        let mut q = self.queue.borrow_mut();
        let take = self.engine.take(q.frames.len());
        self.engine.frame(&q.frames[..take], &mut self.frame);
        q.frames.drain(..take);
        out.copy_from_slice(&self.frame[..out.len()]);
        Ok(true)
    }

    /// The sleep timer has run out: frames wait for sound
    pub const fn asleep(&self) -> bool {
        self.engine.asleep()
    }

    /// Stop or resume capture, for a hidden or shown visualiser
    pub fn set_active(&mut self, active: bool) {
        self.capture(active);
    }

    fn capture(&mut self, on: bool) {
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

    #[test]
    fn layout_reads_channels_as_cava_does() {
        assert_eq!(layout(None, None), Layout::Stereo, "cava's default");
        assert_eq!(layout(Some("stereo"), Some("left")), Layout::Stereo);
        assert_eq!(layout(Some("mono"), None), Layout::Average);
        assert_eq!(layout(Some("mono"), Some("right")), Layout::Right);
    }
}
