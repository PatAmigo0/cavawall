//! Native audio capture: a PipeWire stream driven from cavawall's own event
//! loop, with no thread of its own.
//!
//! The stream is connected without RT_PROCESS, so PipeWire calls `process` on
//! the thread that iterates its main loop - this one, when the event loop
//! finds the loop's fd readable. Frames land in a shared queue that the
//! analysis drains once per frame

use pipewire as pw;
use pw::spa;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;

/// The rate the stream asks for. The graph's own rate on a stock PipeWire, so
/// PipeWire has nothing to resample
pub const RATE: u32 = 48_000;
/// Interleaved left, right
pub const CHANNELS: usize = 2;

/// Frames the analysis has not taken yet, left and right
pub struct Queue {
    pub frames: Vec<[i16; 2]>,
    cap: usize,
    /// Set from the stream's state callback; read and reported by the owner
    pub error: Option<String>,
    /// Frames dropped because nothing drained the queue
    pub dropped: u64,
    /// Frames ever pushed, so a reader can tell what one dispatch brought
    pub arrived: u64,
}

impl Queue {
    /// Room for `cap` frames, made once
    pub fn new(cap: usize) -> Self {
        Self { frames: Vec::with_capacity(cap), cap, error: None, dropped: 0, arrived: 0 }
    }

    /// Raw s16le stereo in. Frames that would overflow it clear it first, as
    /// cava's input does: what a stalled reader left is stale anyway. A burst
    /// longer than the whole queue keeps its newest
    pub fn push(&mut self, bytes: &[u8]) {
        let (frames, _) = bytes.as_chunks::<4>();
        self.arrived += frames.len() as u64;
        let skip = frames.len().saturating_sub(self.cap);
        let frames = &frames[skip..];
        self.dropped += skip as u64;
        if self.frames.len() + frames.len() > self.cap {
            self.dropped += self.frames.len() as u64;
            self.frames.clear();
        }
        self.frames.extend(frames.iter().map(|b| [i16::from_le_bytes([b[0], b[1]]), i16::from_le_bytes([b[2], b[3]])]));
    }
}

/// Fields drop top to bottom: the listeners unhook first, from objects that
/// must still exist then, and the loop under everything goes last
pub struct Capture {
    _listener: pw::stream::StreamListener<()>,
    /// Watched only when capturing a sink's monitor
    playback: Option<Playback>,
    stream: pw::stream::StreamRc,
    _core: pw::core::CoreRc,
    _context: pw::context::ContextRc,
    main_loop: pw::main_loop::MainLoopRc,
}

/// A node watched for its state. The listener goes first: it unhooks from
/// the proxy, which must still exist then
struct Watched {
    _listener: pw::node::NodeListener,
    _node: pw::node::Node,
}

/// A link watched for its state, listener first for the same reason
struct WatchedLink {
    _listener: pw::link::LinkListener,
    _link: pw::link::Link,
}

/// What plays in the graph: which playback streams run, and which links
/// carry data. A sink's monitor carries nothing while neither does
struct Playback {
    _listener: pw::registry::Listener,
    _watched: Rc<RefCell<HashMap<u32, Watched>>>,
    _links: Rc<RefCell<HashMap<u32, WatchedLink>>>,
    running: Rc<RefCell<HashSet<u32>>>,
    /// Every node's media class by id, to tell what a link joins
    classes: Rc<RefCell<HashMap<u32, String>>>,
    /// Links carrying data now: the node out of, the node into
    flowing: Rc<RefCell<HashMap<u32, (u32, u32)>>>,
    _registry: pw::registry::RegistryRc,
}

/// A stream that plays: a player, a browser, a loopback's output side
fn plays(props: Option<&spa::utils::dict::DictRef>) -> bool {
    props.and_then(|p| p.get(*pw::keys::MEDIA_CLASS)).is_some_and(|class| class.starts_with("Stream/Output/Audio"))
}

/// A link that sounds in a sink without a playback stream behind it
fn feeds_a_sink(out: &str, into: &str) -> bool {
    into.starts_with("Audio/Sink") && !out.starts_with("Stream/Output/Audio")
}

impl Playback {
    fn new(core: &pw::core::CoreRc) -> Result<Self, pw::Error> {
        let registry = core.get_registry_rc()?;
        let watched: Rc<RefCell<HashMap<u32, Watched>>> = Rc::default();
        let links: Rc<RefCell<HashMap<u32, WatchedLink>>> = Rc::default();
        let running: Rc<RefCell<HashSet<u32>>> = Rc::default();
        let classes: Rc<RefCell<HashMap<u32, String>>> = Rc::default();
        let flowing: Rc<RefCell<HashMap<u32, (u32, u32)>>> = Rc::default();
        let weak = registry.downgrade();
        let (w_add, r_add, c_add, l_add, f_add) =
            (Rc::clone(&watched), Rc::clone(&running), Rc::clone(&classes), Rc::clone(&links), Rc::clone(&flowing));
        let (w_gone, r_gone, c_gone, l_gone, f_gone) =
            (Rc::clone(&watched), Rc::clone(&running), Rc::clone(&classes), Rc::clone(&links), Rc::clone(&flowing));
        let listener = registry
            .add_listener_local()
            .global(move |global| {
                let Some(registry) = weak.upgrade() else { return };
                if global.type_ == pw::types::ObjectType::Link {
                    // Only a link that would sound in a sink is watched: one
                    // into a monitor reader starts and stops with its reading
                    let node = |key| global.props.and_then(|p| p.get(key)).and_then(|v| v.parse::<u32>().ok());
                    let (Some(out), Some(into)) = (node(*pw::keys::LINK_OUTPUT_NODE), node(*pw::keys::LINK_INPUT_NODE)) else { return };
                    let feeds = {
                        let classes = c_add.borrow();
                        let class = |id| classes.get(&id).map_or("", String::as_str);
                        feeds_a_sink(class(out), class(into))
                    };
                    if !feeds {
                        return;
                    }
                    let Ok(link) = registry.bind::<pw::link::Link, _>(global) else { return };
                    let (id, flowing) = (global.id, Rc::clone(&f_add));
                    let listener = link
                        .add_listener_local()
                        .info(move |info| {
                            if !info.change_mask().contains(pw::link::LinkChangeMask::STATE) {
                                return;
                            }
                            if info.as_raw().state == pw::sys::pw_link_state_PW_LINK_STATE_ACTIVE {
                                flowing.borrow_mut().insert(id, (info.output_node_id(), info.input_node_id()));
                            } else {
                                flowing.borrow_mut().remove(&id);
                            }
                        })
                        .register();
                    l_add.borrow_mut().insert(id, WatchedLink { _listener: listener, _link: link });
                    return;
                }
                if global.type_ != pw::types::ObjectType::Node {
                    return;
                }
                if let Some(class) = global.props.and_then(|p| p.get(*pw::keys::MEDIA_CLASS)) {
                    c_add.borrow_mut().insert(global.id, class.to_owned());
                }
                if !plays(global.props) {
                    return;
                }
                let Ok(node) = registry.bind::<pw::node::Node, _>(global) else { return };
                let (id, running) = (global.id, Rc::clone(&r_add));
                let listener = node
                    .add_listener_local()
                    .info(move |info| {
                        if !info.change_mask().contains(pw::node::NodeChangeMask::STATE) {
                            return;
                        }
                        // The raw state: the typed one panics on an error text
                        // that is not UTF-8
                        if info.as_raw().state == pw::sys::pw_node_state_PW_NODE_STATE_RUNNING {
                            running.borrow_mut().insert(id);
                        } else {
                            running.borrow_mut().remove(&id);
                        }
                    })
                    .register();
                w_add.borrow_mut().insert(id, Watched { _listener: listener, _node: node });
            })
            .global_remove(move |id| {
                r_gone.borrow_mut().remove(&id);
                w_gone.borrow_mut().remove(&id);
                c_gone.borrow_mut().remove(&id);
                f_gone.borrow_mut().remove(&id);
                l_gone.borrow_mut().remove(&id);
            })
            .register();
        Ok(Self { _listener: listener, _watched: watched, _links: links, running, classes, flowing, _registry: registry })
    }

    fn any_running(&self) -> bool {
        if !self.running.borrow().is_empty() {
            return true;
        }
        // Into a sink from what is no playback stream, whose state counts
        // above: a JACK client, or a source linked straight in
        let classes = self.classes.borrow();
        let class = |id| classes.get(&id).map_or("", String::as_str);
        self.flowing.borrow().values().any(|&(out, into)| feeds_a_sink(class(out), class(into)))
    }
}

/// What to capture, as cava reads its `source` for the PipeWire input: unset
/// is the default output's monitor, a name ending in `.monitor` is that sink's
/// monitor, anything else is a source by name
fn target(source: Option<&str>) -> (bool, Option<&str>) {
    match source {
        None => (true, None),
        Some(s) => match s.strip_suffix(".monitor") {
            Some(sink) => (true, Some(sink)),
            None => (false, Some(s)),
        },
    }
}

impl Capture {
    /// Connect a capture stream that fills `queue`
    pub fn new(source: Option<&str>, latency_frames: u32, queue: Rc<RefCell<Queue>>) -> Result<Self, String> {
        pw::init();
        let err = |what: &str, e: pw::Error| format!("PipeWire: {what}: {e}");
        let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(|e| err("cannot create a loop", e))?;
        let context = pw::context::ContextRc::new(&main_loop, None).map_err(|e| err("cannot create a context", e))?;
        let core = context.connect_rc(None).map_err(|e| err("cannot connect; is PipeWire running?", e))?;

        let mut props = pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Music",
            *pw::keys::APP_NAME => "cavawall",
            *pw::keys::NODE_NAME => "cavawall",
            *pw::keys::NODE_LATENCY => format!("{latency_frames}/{RATE}"),
        };
        let (sink, name) = target(source);
        if sink {
            props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
        }
        if let Some(name) = name {
            props.insert(*pw::keys::TARGET_OBJECT, name);
        }

        let stream = pw::stream::StreamRc::new(core.clone(), "cavawall", props)
            .map_err(|e| err("cannot create the stream", e))?;
        let q_process = Rc::clone(&queue);
        let q_state = queue;
        let listener = stream
            .add_local_listener_with_user_data(())
            .state_changed(move |_, (), _, new| {
                if let pw::stream::StreamState::Error(e) = new {
                    q_state.borrow_mut().error = Some(e);
                }
            })
            .process(move |stream, ()| {
                let Some(mut buffer) = stream.dequeue_buffer() else { return };
                let Some(data) = buffer.datas_mut().first_mut() else { return };
                let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(bytes) = data.data() else { return };
                let Some(bytes) = bytes.get(offset..offset + size) else { return };
                q_process.borrow_mut().push(bytes);
            })
            .register()
            .map_err(|e| err("cannot listen to the stream", e))?;

        let mut info = spa::param::audio::AudioInfoRaw::new();
        info.set_format(spa::param::audio::AudioFormat::S16LE);
        info.set_rate(RATE);
        info.set_channels(CHANNELS as u32);
        let object = spa::pod::Object {
            type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: spa::param::ParamType::EnumFormat.as_raw(),
            properties: info.into(),
        };
        let bytes = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(object),
        )
        .map_err(|e| format!("PipeWire: cannot describe the format: {e:?}"))?
        .0
        .into_inner();
        let pod = spa::pod::Pod::from_bytes(&bytes).ok_or("PipeWire: the format did not serialise")?;
        stream
            .connect(
                spa::utils::Direction::Input,
                None,
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut [pod],
            )
            .map_err(|e| err("cannot connect the stream", e))?;
        // Unwatched, a monitor is listened to all through sleep: dearer, never deaf
        let playback = if sink { Playback::new(&core).ok() } else { None };

        Ok(Self { main_loop, _context: context, _core: core, stream, _listener: listener, playback })
    }

    /// Whether sound can reach this capture now: a stream plays, or the
    /// source is not a sink's monitor and might hear anything
    pub fn may_hear(&self) -> bool {
        self.playback.as_ref().is_none_or(Playback::any_running)
    }

    /// A duplicate of the loop's fd, for the event loop to watch: readable
    /// means PipeWire has work, done by `dispatch`
    pub fn fd(&self) -> std::io::Result<OwnedFd> {
        let raw = self.main_loop.loop_().fd().as_raw_fd();
        // SAFETY: dup of a descriptor the PipeWire loop owns and keeps open
        // for its own life; the duplicate is ours alone
        let dup = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: freshly duplicated, owned by nothing else
        Ok(unsafe { OwnedFd::from_raw_fd(dup) })
    }

    /// Run what PipeWire has ready, without blocking: stream events and the
    /// `process` callbacks that fill the queue
    pub fn dispatch(&self) {
        self.main_loop.loop_().iterate(pw::loop_::Timeout::None);
    }

    /// Stop or resume delivery, for a paused visualiser
    pub fn set_active(&self, active: bool) {
        let _ = self.stream.set_active(active);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_follow_cavas_source_rules() {
        assert_eq!(target(None), (true, None), "the default output's monitor");
        assert_eq!(target(Some("easyeffects_sink.monitor")), (true, Some("easyeffects_sink")));
        assert_eq!(target(Some("alsa_input.mic")), (false, Some("alsa_input.mic")));
    }

    /// A sink sounds from a source linked straight in, or a JACK client; a
    /// playback stream counts by its own state, and a monitor read is no sound
    #[test]
    fn links_into_a_sink_from_anything_but_a_stream_count() {
        assert!(feeds_a_sink("Audio/Source", "Audio/Sink"), "a source linked straight in");
        assert!(feeds_a_sink("", "Audio/Sink"), "a client with no class, as JACK's can be");
        assert!(!feeds_a_sink("Stream/Output/Audio", "Audio/Sink"), "a player: its node state counts");
        assert!(!feeds_a_sink("Audio/Sink", "Stream/Input/Audio"), "a monitor read, as cavawall's own");
    }

    #[test]
    fn a_queue_that_would_overflow_starts_over() {
        let mut q = Queue::new(3);
        q.push(&[1, 0, 2, 0, 3, 0, 4, 0]);
        q.push(&[5, 0, 6, 0, 7]);
        assert_eq!(q.frames, [[1, 2], [3, 4], [5, 6]], "a stray byte is left out");
        q.push(&[8, 0, 9, 0]);
        assert_eq!(q.frames, [[8, 9]]);
        assert_eq!(q.dropped, 3);
        q.push(&[1, 0, 1, 0, 2, 0, 2, 0, 3, 0, 3, 0, 4, 0, 4, 0, 5, 0, 5, 0]);
        assert_eq!(q.frames, [[3, 3], [4, 4], [5, 5]], "a burst past the queue keeps its newest");
        assert_eq!(q.dropped, 3 + 2 + 1, "its oldest two, and the one queued before it");
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Needs a running PipeWire: `cargo test --release capture -- --ignored`
    #[test]
    #[ignore = "needs a PipeWire session"]
    fn captures_a_second_of_the_default_output() {
        let queue = Rc::new(RefCell::new(Queue::new(RATE as usize)));
        let cap = Capture::new(None, 512, Rc::clone(&queue)).expect("connect");
        let fd = cap.fd().expect("fd");
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(1) {
            let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd for the duration of the call
            unsafe { libc::poll(&raw mut pfd, 1, 50) };
            cap.dispatch();
        }
        let q = queue.borrow();
        assert!(q.error.is_none(), "{:?}", q.error);
        eprintln!("captured {} frames, dropped {}", q.frames.len(), q.dropped);
        assert!(q.frames.len() > RATE as usize / 2, "about a second of frames");
    }
}
