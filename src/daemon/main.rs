extern crate khronos_egl as egl;

use gl::types::{GLsizei, GLsizeiptr};
use smithay_client_toolkit::registry::ProvidesRegistryState;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region},
    output::{OutputHandler, OutputInfo, OutputState},
    registry::RegistryState,
};
use smithay_client_toolkit::{
    delegate_dispatch2, delegate_registry, registry_handlers,
};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::Proxy;
use wayland_client::{
    globals::{registry_queue_init, GlobalList},
    protocol::{wl_output, wl_surface},
    Connection, EventQueue, QueueHandle,
};
use wayland_egl::WlEglSurface;

use egl::API as egl;
use std::sync::atomic::{AtomicBool, Ordering};

// Set from the SIGTERM/SIGINT handler, which also writes WAKE so the event
// loop, asleep with no timeout, wakes to act on it
static EXITING: AtomicBool = AtomicBool::new(false);
/// An eventfd the loop watches; -1 until startup creates it
static WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Below this, a bar counts as silence. One threshold for both halves of one
/// decision, park and unpark: two would park at one level and wake at another
const SILENCE_THRESHOLD: f32 = 0.005;
/// The same threshold in cava's raw 16-bit units, for comparing without
/// unpacking to f32 first
const SILENCE_RAW: u16 = (SILENCE_THRESHOLD * 65530.0) as u16;

/// How long frames go unanswered by the compositor before capture pauses
const STALL: Duration = Duration::from_secs(2);

/// Frames of continuous silence before parking. Measured, not guessed: with
/// monstercat=1.5 and noise_reduction=60 a tone cut from full volume decays
/// below the threshold in 8 frames (0.18s). 23 frames is 0.51s - roughly 3x
/// the real decay, the remainder being hysteresis so that a gap between tracks
/// does not park and unpark repeatedly
const SILENT_GRACE_FRAMES: u32 = 23;

/// Is this raw cava frame silence?
///
/// The one place that question is answered, per frame as it arrives, in
/// cava's own units, so no height is converted to f32 on the way
fn is_silent(frame: &[u16]) -> bool {
    frame.iter().all(|&s| s <= SILENCE_RAW)
}

/// The bars to draw and the bars to ask cava for, from the configured count
///
/// Zero divides by zero in the bar-width maths. The ceiling is cava's: its
/// raw output stops at 1024 bars in stereo and 512 in mono (cava 1.0.0,
/// measured), and exits on more. Stereo splits the bars between the two
/// channels and cava refuses an odd count, so it is asked for one more and
/// the last - the right channel's highest band - is read and dropped
fn cava_bar_counts(bars: u32, stereo: bool) -> (u32, u32) {
    let drawn = bars.clamp(1, if stereo { 1024 } else { 512 });
    (drawn, drawn + u32::from(stereo && drawn % 2 == 1))
}

/// CAVAWALL_DEBUG, resolved once. Some of the call sites below sit in the
/// per-frame path, and env::var allocates a String and takes the process-wide
/// environment lock on every call - not something to do 45 times a second
/// just to decide not to print
fn debug_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env::var_os("CAVAWALL_DEBUG").is_some_and(|v| v != "0"))
}

extern "C" fn on_terminate(_sig: libc::c_int) {
    // Only async-signal-safe work here: a flag and one write(2)
    EXITING.store(true, Ordering::SeqCst);
    let fd = WAKE.load(Ordering::Relaxed);
    if fd >= 0 {
        let one = 1u64;
        // SAFETY: write is async-signal-safe; eight bytes is an eventfd's unit
        unsafe { libc::write(fd, (&raw const one).cast(), 8) };
    }
}
use std::ffi::{CStr, CString};
use std::process::exit;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::{env, fs, ptr};
use std::{
    thread::sleep,
    time::{Duration, Instant},
};

mod audio;
mod desktop;
mod dormant;
mod events;
mod outputs;
mod process;
mod render;
mod serve;
mod startup;
use desktop::{hypr, plugin, toplevel, wayland};
use render::{geometry, gpu, look, program, scene, view};

use events::{Clock, Poll, Source};
use render::{bar_band, circle_extent, curve_damage_rects, curve_extent, damage_rects, moved_visibly, pixel_step, reveal_map, surface_map, BarPlacement, CurveDamage, DamageMap, DamageShape};

use cavawall::{config, control, curve, fatal, say, wallpaper};
use config::WallpaperConfig;
use cavawall::math::fma;
use config::*;
use std::collections::HashSet;
use cavawall::scheme;
pub mod cli_help;
use cli_help::dispatch;

/// Log a resolved palette as hex, which is how it is written in the config and
/// in the scheme - printing the f32 quads it becomes would be unreadable
fn debug_palette(what: &str, rgba: &[[f32; 4]]) {
    if !debug_enabled() {
        return;
    }
    let stops: Vec<String> = rgba
        .iter()
        .map(|c| {
            format!(
                "#{:02x}{:02x}{:02x}@{:.2}",
                (c[0] * 255.0).round() as u8,
                (c[1] * 255.0).round() as u8,
                (c[2] * 255.0).round() as u8,
                c[3]
            )
        })
        .collect();
    say!("{what} palette: {}", stops.join(" "));
}

fn main() {
    startup::run();
}

/// What the loop watches that `AppState` does not own
struct Sources {
    control: Option<std::os::unix::net::UnixListener>,
    hypr: Option<std::os::unix::net::UnixStream>,
    /// Open for as long as they are watched; their owners read them
    held: Vec<OwnedFd>,
}

/// Which monitors get bars
enum Placement {
    /// One: the pin, else preferred_output's or the automatic pick
    One,
    /// Every monitor but the skipped. `own_looks` gives each its wallpaper's
    /// settings; without it every one draws the first look
    All { skip: Vec<String>, own_looks: bool },
}

struct AppState {
    /// Parked: silent, not committing, waiting for audio on the idle tick
    idle: bool,
    /// Capture stopped while nothing can show what it would make
    audio_paused: bool,
    /// No view's frame callbacks are coming: capture waits for the first one
    stalled: bool,
    /// The compositor's socket may wake the loop: see `wants_compositor`
    compositor_armed: bool,
    silent_frames: u32,
    clock: Clock,
    /// The rate every engine runs at: the highest any look asks for
    framerate: u32,
    /// Every set of settings in use, and every monitor drawn on. Looks are
    /// made at startup and never removed, so a view's index into them holds
    looks: Vec<look::Look>,
    views: Vec<view::View>,
    next_view: u32,
    /// None while the Hyprland plugin draws: no EGL, no GL, no driver
    gpu: Option<gpu::Gpu>,
    /// Frames go through the Hyprland plugin, one connection per view
    through_plugin: bool,
    /// Why frames do or do not go through the plugin, and where it listens
    plugin_presence: plugin::Presence,
    plugin_socket: Option<PathBuf>,
    /// The connection startup made, for the first view
    spare_link: Option<plugin::Link>,
    placement: Placement,
    /// The wallpaper each output showed when last read, in own-look mode, and
    /// wallpapers found turned off
    shown_keys: Vec<(String, Option<String>)>,
    off_keys: HashSet<String>,
    /// The one wallpaper otherwise: what `[general] outputs` unset follows
    wallpaper_key: Option<String>,
    qh: QueueHandle<Self>,
    poll: Poll,
    audio: audio::Audio,
    registry_state: RegistryState,
    output_state: OutputState,
    layer_shell: LayerShell,
    compositor: CompositorState,
    viewporter: Option<wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter>,
    /// Tells when a monitor turns off, which frame callbacks may not
    power_manager: Option<wayland_protocols_wlr::output_power_management::v1::client::zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1>,
    conn: Connection,
    /// None when neither the palette, the bar count, a wallpaper nor the
    /// plugin is followed
    watch: Option<scheme::Watch>,
    /// Which config file this instance read, and the directory holding it
    /// and `wallpapers/`
    config_path: PathBuf,
    config_dir: PathBuf,
    /// Wallpapers with a curve still in config.toml rather than a file
    legacy_curves: HashSet<String>,
    /// Only read to restore the clear colour if a re-exec fails
    background_color: [f32; 4],
    /// Explicit output pin: CAVAWALL_OUTPUT, else preferred_output with one
    /// monitor. None chooses: an external monitor first, else the panel
    pinned_output: Option<String>,
    /// `general.on_fullscreen`, and the monitors a visible fullscreen window
    /// covers right now. Empty and untouched when the policy is ignore
    on_fullscreen: FullscreenPolicy,
    covered: std::collections::BTreeSet<String>,
    /// A line of Hyprland events split across reads
    hypr_partial: Vec<u8>,
    /// The coverage query in flight, its reply so far, and whether events
    /// arrived meanwhile that need one more
    hypr_reply: Vec<u8>,
    hypr_busy: bool,
    hypr_again: bool,
    hypr_query: Option<std::os::unix::net::UnixStream>,
    /// Windows from the foreign-toplevel protocol, where Hyprland's IPC is
    /// not there to ask
    toplevels: toplevel::Toplevels,
    /// `general.sharp`; without a viewporter too, the compositor scales a
    /// logical buffer
    sharp: bool,
    /// False until the startup roundtrip has enumerated every output, so the
    /// first placement sees them all rather than flashing onto the first
    startup_settled: bool,
}

impl AppState {
    /// Paint one fully transparent frame and commit it before exiting, so the
    /// compositor is left with a clean surface rather than our last set of
    /// bars. Without this a hard kill leaves that frame visible on the
    /// background until something else forces a repaint
    fn clear_and_exit(&mut self, why: &str) -> ! {
        self.clear_and_exit_with(why, 0)
    }

    /// `code` 1 has systemd's Restart=on-failure start us again
    fn clear_and_exit_with(&mut self, why: &str, code: i32) -> ! {
        say!("stopping: {why}");
        cavawall::log::exited(why);
        cavawall::notify::send(NotifyEvent::Stop, &format!("stopped: {why}"));
        self.clear_surfaces();
        control::unbind();
        std::process::exit(code);
    }

    /// Present one transparent frame on every surface shown and wait for them
    /// to reach the compositor: Hyprland does not reliably repaint under a
    /// layer surface that just vanishes. The plugin clears when its socket
    /// closes, at exit
    fn clear_surfaces(&mut self) {
        let Some(gpu) = &mut self.gpu else { return };
        let mut cleared = false;
        for v in &self.views {
            let Some(vgl) = &v.gl else { continue };
            gpu.make_current(v.id, vgl.egl_surface);
            // SAFETY: a context is current on this view's surface
            unsafe {
                gl::Viewport(0, 0, v.width as GLsizei, v.height as GLsizei);
                gl::ClearColor(0.0, 0.0, 0.0, 0.0);
                gl::Clear(gl::COLOR_BUFFER_BIT);
            }
            let _ = egl.swap_buffers(gpu.display, vgl.egl_surface);
            cleared = true;
        }
        gpu.bound = None;
        // Round-trip so the commits reach the compositor before our objects
        // are destroyed
        if cleared {
            let _ = self.conn.roundtrip();
        }
    }

    /// Act on the external watches: a new palette, a new bar count or a new
    /// wallpaper. An event source, so this runs only when a file changed. It
    /// has to drain regardless: the source is level-triggered
    pub fn poll_external(&mut self) {
        let changed = self.watch.as_mut().map_or_default(scheme::Watch::take);
        self.act_on(changed);
    }

    /// Whether `key` has settings of its own, looked for now, so a file
    /// written since startup counts
    fn has_settings(&self, key: Option<&str>) -> bool {
        key.is_some_and(|k| self.legacy_curves.contains(k) || WallpaperConfig::path(&self.config_dir, k).exists())
    }

    /// What poll_external does with a set of changes; `cavawall refresh`
    /// comes here directly
    fn act_on(&mut self, changed: scheme::Changed) {
        if (changed.scheme || changed.shell || changed.wallpaper || changed.plugin) && debug_enabled() {
            say!("watch fired scheme={} shell={} wallpaper={} plugin={}", changed.scheme, changed.shell, changed.wallpaper, changed.plugin);
        }
        // Whatever the link was, it went to the plugin before this one. A
        // fresh start connects, with no driver loaded
        if changed.plugin {
            say!("the Hyprland plugin loaded; starting over to draw through it");
            self.reexec_with(process::Pin::Keep, &[]);
        }
        // Only a count that came from the shell follows it. Every settings
        // change rewrites the whole of shell.json, so compare before acting:
        // an unrelated toggle must not restart the visualiser
        if changed.shell
            && let Some(n) = scheme::bar_count()
            && self.looks.iter().any(|l| l.bars_follow_shell && l.bars_pool != n)
        {
            self.reexec();
        }
        // A look is resolved against one wallpaper, and everything downstream -
        // the program, the bar count, the surface - is fixed at startup.
        // Re-exec is the implementation of startup that already works
        if changed.wallpaper {
            self.wallpaper_changed();
        }
        if changed.scheme {
            self.reload_colors();
        }
    }

    /// A wallpaper changed somewhere. Nothing to do when neither side has
    /// settings of its own: both draw the defaults, and restarting to keep
    /// drawing the same thing is churn seen as a flicker
    fn wallpaper_changed(&mut self) {
        if matches!(self.placement, Placement::All { own_looks: true, .. }) {
            let shown = cavawall::wallpaper::shown();
            let mut hashed: Vec<(PathBuf, Option<String>)> = Vec::new();
            let mut restart = false;
            for i in 0..self.shown_keys.len() {
                let key = shown.on(&self.shown_keys[i].0).and_then(|p| key_of(p, &mut hashed));
                let old = &self.shown_keys[i].1;
                if key != *old && (self.has_settings(old.as_deref()) || self.has_settings(key.as_deref())) {
                    if debug_enabled() {
                        say!("wallpaper on {} changed {old:?} -> {key:?}, restarting", self.shown_keys[i].0);
                    }
                    restart = true;
                }
                self.shown_keys[i].1 = key;
            }
            if restart {
                self.reexec();
            }
            return;
        }
        let key = wallpaper::current().and_then(|w| wallpaper::content_key(&w));
        let own = self.looks.first().is_some_and(|l| l.own_settings);
        if key != self.wallpaper_key && (own || self.has_settings(key.as_deref())) {
            if debug_enabled() {
                say!("wallpaper changed {:?} -> {key:?}, restarting", self.wallpaper_key);
            }
            self.reexec();
        }
        self.wallpaper_key = key;
    }

    /// Start over: a new bar count, wallpaper or config cannot be applied in
    /// place. exec keeps the PID, so the service sees its main process carry
    /// on and there is never a moment with zero or two instances
    fn reexec(&mut self) {
        self.reexec_with(process::Pin::Keep, &[]);
    }

    /// `reexec`, doing what `pin` says with CAVAWALL_OUTPUT and adding `set`
    /// to the environment
    fn reexec_with(&mut self, pin: process::Pin, set: &[(&str, &str)]) {
        // On exec our Wayland connection closes exactly as it would on a kill
        self.clear_surfaces();
        process::reap_children();
        let err = process::exec_self(pin, set);
        // Only reachable if the exec failed: carrying on beats dying over a
        // settings change, and the next draw repaints what was cleared. The
        // clear colour goes back, being set once at startup
        if self.gpu.is_some() {
            let [r, g, b, a] = self.background_color;
            // SAFETY: a context is current whenever there is a Gpu
            unsafe { gl::ClearColor(r, g, b, a) };
        }
        say!("re-exec failed, carrying on as before: {err}");
    }

    /// Re-resolve the palettes against the current scheme and re-upload them.
    /// Nothing reachable from here changes a stop COUNT, so no geometry is
    /// invalidated and the next frame draws in the new colours
    ///
    /// A scheme that will not read leaves the palettes alone: it is written
    /// while we may be reading it, and a flash of the fallback palette each
    /// time the wallpaper changes would be worse than a frame of staleness
    fn reload_colors(&mut self) {
        // `cavawall refresh` asks too, and must not switch a static palette
        // to live colours
        if !self.looks.iter().any(|l| l.follow_colors) {
            return;
        }
        let Some(live) = scheme::colours() else { return };
        for li in 0..self.looks.len() {
            if !self.looks[li].follow_colors {
                continue;
            }
            self.looks[li].recolour(&live);
            if let Some(gpu) = &mut self.gpu {
                gpu.bound = None;
                // SAFETY: a context is current whenever there is a Gpu
                unsafe { self.looks[li].upload_colours() };
            }
            for i in 0..self.views.len() {
                if self.views[i].look != li {
                    continue;
                }
                // Every bar is repainted in new colours, which heights do not
                // describe
                self.views[i].force_full_damage = true;
                self.send_scene(i);
            }
        }
    }

    /// Hand the plugin what view `i` would show. Whenever that changes
    fn send_scene(&mut self, i: usize) {
        if self.views[i].link.is_none() {
            return;
        }
        let li = self.views[i].look;
        let reveal = self.looks[li].reveal_pixels();
        let mut link = self.views[i].link.take();
        let result = {
            let (view, look) = (&self.views[i], &self.looks[li]);
            let mask = view.mask(look);
            match (view.scene(look, mask.as_ref(), reveal.as_ref()), link.as_mut()) {
                (Some(scene), Some(link)) => link.setup(&scene),
                _ => Ok(()),
            }
        };
        self.views[i].link = link;
        if let Err(e) = result {
            say!("the setup did not reach the Hyprland plugin ({e})");
            self.plugin_gone(i);
        }
    }

    /// A plugin socket has something: word on its monitor, or its going
    fn plugin_heard(&mut self) {
        for i in 0..self.views.len() {
            let Some(link) = &self.views[i].link else { continue };
            match link.receive() {
                plugin::Heard::Nothing => {}
                plugin::Heard::Monitor(on) => self.monitor_shows(i, on),
                plugin::Heard::Gone(why) => self.plugin_left(why),
            }
        }
    }

    /// View `i`'s connection failed or closed
    fn plugin_gone(&mut self, i: usize) {
        let why = self.views[i].link.as_ref().and_then(plugin::Link::reason);
        self.plugin_left(why);
    }

    /// The plugin closed, refused a scene or was unloaded. Its surfaces were
    /// never given a driver, so the next image, told why, draws on them
    fn plugin_left(&mut self, why: Option<String>) {
        match &why {
            Some(why) => say!("the Hyprland plugin turned the scene down ({why}); drawing on the surface"),
            None => say!("the Hyprland plugin went away; drawing on the surface"),
        }
        let why = why.unwrap_or_default();
        self.reexec_with(process::Pin::Keep, &[("CAVAWALL_PLUGIN_LEFT", why.as_str())]);
    }

    /// The file Hyprland loaded the plugin from, marked when it has been
    /// rebuilt since, for `status`
    fn plugin_file(&self) -> Option<String> {
        let plugin::Presence::Connected { hyprland: Some(pid) } = self.plugin_presence else { return None };
        let (file, replaced) = cavawall::compositor::loaded_file(pid)?;
        Some(if replaced { format!("{file} (rebuilt since it loaded; load it again to use the new one)") } else { file })
    }

    /// Sleep until something happens, handle it, and again, for good
    fn run(mut self, mut queue: EventQueue<Self>, mut sources: Sources) -> ! {
        loop {
            if EXITING.load(Ordering::Relaxed) {
                self.clear_and_exit("SIGTERM or SIGINT");
            }
            if let Err(e) = queue.dispatch_pending(&mut self) {
                Self::connection_lost(&e.to_string());
            }
            if self.stalled && self.views.iter().any(|v| !v.frame_pending) {
                self.resume();
            }
            // Configures come in pairs; the scene goes once both are in
            for i in 0..self.views.len() {
                if std::mem::take(&mut self.views[i].scene_owed) {
                    self.send_scene(i);
                }
            }
            // A frame callback dispatched just now lets a waiting frame go
            // here, not after the next wakeup
            self.maybe_draw();
            if let Err(e) = events::flush(&queue) {
                Self::connection_lost(&e);
            }
            let want = self.wants_compositor();
            if want != self.compositor_armed {
                let _ = self.poll.arm(self.conn.backend().poll_fd(), Source::Wayland, want);
                self.compositor_armed = want;
            }
            // None: events are queued already, so dispatch them first
            let guard = match want.then(|| queue.prepare_read()) {
                Some(None) => continue,
                Some(guard) => guard,
                None => None,
            };
            let deadline = self.on_clock().then(|| self.clock.deadline());
            let ready = self.poll.wait(deadline).unwrap_or_else(|e| fatal!("the event loop stopped: {e}"));
            let now = Instant::now();
            // Read or let go before anything else touches the connection: a
            // swap waits for every reader, and this one would never come
            if ready.has(Source::Wayland) {
                self.compositor_armed = false;
                let read = match guard {
                    Some(guard) => events::read(guard),
                    None => events::sync(&mut queue, &mut self),
                };
                if let Err(e) = read.and_then(|()| queue.dispatch_pending(&mut self).map(drop).map_err(|e| e.to_string())) {
                    Self::connection_lost(&e);
                }
            } else {
                drop(guard);
            }
            if ready.has(Source::Wake) {
                self.clear_and_exit("SIGTERM or SIGINT");
            }
            if ready.has(Source::Control)
                && let Some(listener) = &sources.control
            {
                while let Ok((stream, _)) = listener.accept() {
                    self.serve_control(&stream);
                }
            }
            if ready.has(Source::Watch) {
                self.poll_external();
            }
            if ready.has(Source::Hypr)
                && let Some(events) = sources.hypr.as_mut()
                && !self.on_hypr(events)
            {
                self.poll.remove(events.as_fd());
                sources.hypr = None;
            }
            if ready.has(Source::HyprQuery) {
                self.on_hypr_reply();
            }
            if ready.has(Source::Plugin) {
                self.plugin_heard();
            }
            let rides = ready.has(Source::Audio) && self.on_audio_input(now);
            if rides || (self.on_clock() && now >= self.clock.deadline()) {
                self.make_frame(now, &mut queue);
            }
            self.maybe_draw();
        }
    }

    fn connection_lost(e: &str) -> ! {
        fatal!("the compositor connection failed ({e}); the compositor most likely closed");
    }

    /// Frames come on the clock: not while paused, and not asleep, when only
    /// sound brings one
    const fn on_clock(&self) -> bool {
        !self.audio_paused && !self.audio.asleep()
    }

    /// Whether the compositor's events wake the loop rather than wait for
    /// the next frame to read them: no frames are coming, or one is made
    /// and waits on a callback
    fn wants_compositor(&self) -> bool {
        self.audio_paused
            || self.audio.asleep()
            || self.views.is_empty()
            || (!self.idle && self.views.iter().any(|v| !v.dark && v.fresh && (!v.redraw || v.frame_pending)))
    }

    /// Draw each view whose two halves are in: its compositor wants a frame,
    /// and the analysis has made one. Whichever arrives second draws it
    fn maybe_draw(&mut self) {
        if self.idle {
            return;
        }
        for i in 0..self.views.len() {
            let v = &self.views[i];
            if v.redraw && v.fresh && !v.frame_pending && !v.dark {
                self.draw(i);
            }
        }
    }

    /// One frame from the audio taken since the last. What the compositor
    /// sent comes first, so a frame callback that arrived since lets this
    /// frame be drawn
    fn make_frame(&mut self, now: Instant, queue: &mut EventQueue<Self>) {
        if let Err(e) = events::sync(queue, self) {
            Self::connection_lost(&e);
        }
        // Each view's last drawn frame's callback still out a whole frame later
        for v in &mut self.views {
            v.unanswered = if v.frame_pending { v.unanswered + 1 } else { 0 };
        }
        let period = self.clock.period;
        if !self.views.is_empty() && self.views.iter().all(|v| period * v.unanswered > STALL) {
            self.stall();
            return;
        }
        self.on_audio_tick();
        self.clock.made(now);
    }

    /// No compositor has shown anything for `STALL`: the outputs are off or
    /// locked. Capture waits for a callback, which comes once one shows again
    fn stall(&mut self) {
        if debug_enabled() {
            say!("no frame callback for {STALL:?} on any monitor; capture paused");
        }
        self.stalled = true;
        self.sync_capture();
    }

    fn resume(&mut self) {
        if debug_enabled() {
            say!("frame callback back; capture resumed");
        }
        self.stalled = false;
        for v in &mut self.views {
            v.unanswered = 0;
        }
        self.sync_capture();
    }

    /// Capture runs while something can show it: a view on a lit monitor
    /// whose frames are being answered. What was queued across a pause is
    /// stale, and the clock starts over
    fn sync_capture(&mut self) {
        let wanted = !self.stalled && self.views.iter().any(|v| !v.dark);
        if wanted != self.audio_paused {
            return;
        }
        self.audio.set_active(wanted);
        self.audio_paused = !wanted;
        if wanted {
            self.clock.restart(Instant::now());
        }
    }

    /// One frame of analysis for every look, unless the sleep timer has it
    /// asleep
    fn on_audio_tick(&mut self) {
        if self.audio_paused {
            return;
        }
        match self.audio.tick() {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => self.clear_and_exit_with(&e, 1),
        }
        let mut loud = false;
        for l in &mut self.looks {
            l.frame.copy_from_slice(&self.audio.frame(l.row)[..l.frame.len()]);
            loud |= !is_silent(&l.frame);
        }
        if loud {
            self.silent_frames = 0;
        } else {
            self.silent_frames = self.silent_frames.saturating_add(1);
        }
        self.frames_arrived(loud);
    }

    /// The audio source has work. True when the sound just taken carries a
    /// frame: near a due one, or asleep, the first sound that is not silence
    fn on_audio_input(&mut self, now: Instant) -> bool {
        let sound = self.audio.dispatch().unwrap_or_else(|e| self.clear_and_exit_with(&e, 1));
        sound && !self.audio_paused && (self.audio.asleep() || self.clock.rides(now))
    }

    /// A new frame is in every look; `loud` says whether any is over the
    /// silence threshold
    fn frames_arrived(&mut self, loud: bool) {
        for v in &mut self.views {
            v.fresh = true;
        }
        if self.idle {
            if !loud {
                return;
            }
            self.idle = false;
            // Parked frames were never presented, so each prev_frame describes
            // one older than what is on screen
            for v in &mut self.views {
                v.force_full_damage = true;
                v.redraw = true;
            }
        } else if self.silent_frames > SILENT_GRACE_FRAMES && self.views.iter().any(|v| v.prev_frame.iter().any(|&b| b != 0)) {
            // Silent is not zero: bars under the threshold are still a few
            // pixels tall, and parking froze them on screen as a line. Present
            // flat frames first and park on the next silent one; zero height is
            // a degenerate quad in every mode, so nothing is left behind
            for l in &mut self.looks {
                l.frame.fill(0);
            }
        } else if self.silent_frames > SILENT_GRACE_FRAMES {
            // PARK: no draw and no commit. Hyprland damages a layer by its
            // geometry on any commit, so even a bufferless one recomposites the
            // band. The grace lets the bars finish falling first, and a gap
            // between tracks does not park and unpark repeatedly
            if debug_enabled() {
                say!("parking (silent_frames={})", self.silent_frames);
            }
            self.idle = true;
            return;
        }
        self.maybe_draw();
    }

    /// A window's fullscreen state or outputs changed, from foreign-toplevel
    pub fn recheck_toplevels(&mut self, qh: &QueueHandle<Self>) {
        let now = self.toplevels.covered(|o| self.output_state.info(o)?.name);
        if now != self.covered {
            self.covered = now;
            self.retarget(qh);
        }
    }

    /// Hyprland said something that may cover or uncover a monitor.
    /// Returns false once the socket has closed, and the source must go
    pub fn on_hypr(&mut self, events: &mut std::os::unix::net::UnixStream) -> bool {
        match hypr::relevant(events, &mut self.hypr_partial) {
            None => {
                say!("Hyprland closed its event socket; fullscreen windows are no longer followed until a restart");
                return false;
            }
            Some(false) => return true,
            Some(true) => {}
        }
        // One query at a time: a burst of events while one is out asks once
        // more when it lands, not once per event
        if self.hypr_busy {
            self.hypr_again = true;
        } else {
            self.ask_hypr();
        }
        true
    }

    /// Send the coverage query and let the loop collect the reply
    fn ask_hypr(&mut self) {
        let Some(stream) = hypr::query() else { return };
        if self.poll.add(stream.as_fd(), Source::HyprQuery).is_err() {
            return;
        }
        self.hypr_busy = true;
        self.hypr_reply.clear();
        self.hypr_query = Some(stream);
    }

    /// The coverage query's reply, or part of it, came in
    fn on_hypr_reply(&mut self) {
        let Some(stream) = self.hypr_query.as_mut() else { return };
        let done = hypr::read_reply(stream, &mut self.hypr_reply);
        if done == Some(false) {
            return;
        }
        if let Some(stream) = self.hypr_query.take() {
            self.poll.remove(stream.as_fd());
        }
        self.hypr_busy = false;
        // Unreadable is not "nothing covered": keep the last answer
        if let Some(now) = done.and_then(|_| hypr::parse_covered(&self.hypr_reply))
            && now != self.covered
        {
            self.covered = now;
            let qh = self.qh.clone();
            self.retarget(&qh);
        }
        if std::mem::take(&mut self.hypr_again) {
            self.ask_hypr();
        }
    }

    /// Render view `i`'s look's newest frame. Only ever called from
    /// `maybe_draw`
    fn draw(&mut self, i: usize) {
        let Self { views, looks, gpu, qh, .. } = self;
        let v = &mut views[i];
        let look = &looks[v.look];
        v.redraw = false;
        v.fresh = false;
        // Heights that move no edge a pixel draw the same picture, so there
        // is nothing to present. No commit is the saving; with no callback
        // coming, the next tick reads the next frame
        if !v.force_full_damage && !moved_visibly(&look.frame, &v.prev_frame, v.pixel_step) {
            v.redraw = true;
            return;
        }
        // The compositor draws: hand over the heights and what they moved, and
        // the next frame is owed at once, with no callback to wait for
        if v.link.is_some() {
            let mut boxes = [[0; 4]; render::DAMAGE_BUCKETS];
            let moved = if v.force_full_damage { None } else { v.moved_rects(look, &mut boxes) };
            if let Some(link) = &mut v.link {
                link.frame(&look.frame, moved.map(|n| &boxes[..n]));
            }
            v.prev_frame.copy_from_slice(&look.frame);
            v.force_full_damage = false;
            v.redraw = true;
            return;
        }
        // Made here rather than per configure: Hyprland sends them in pairs
        let mask = if v.mask_owed && v.gl.as_ref().is_some_and(|g| g.mask_texture != 0) { v.mask(look) } else { None };
        v.mask_owed = false;
        // Worked out before the GL state is borrowed for the draw
        let mut boxes = [[0; 4]; render::DAMAGE_BUCKETS];
        let moved = if gpu.as_ref().is_some_and(|g| g.swap_damage.is_some()) && !v.force_full_damage { v.moved_rects(look, &mut boxes) } else { None };
        let (Some(gpu), Some(vgl), Some(lgl)) = (gpu.as_mut(), v.gl.as_mut(), look.gl.as_ref()) else { return };
        gpu.make_current(v.id, vgl.egl_surface);
        if let Some((bits, size)) = &mask {
            // SAFETY: a context is current on this view's surface, and the
            // texture is this view's own, on the unit its draws read
            unsafe { view::upload_mask(vgl.mask_texture, bits, *size) };
        }
        if gpu.bound != Some(v.id) {
            // SAFETY: a context is current on this view's surface, and both
            // the look's objects and the view's are live
            unsafe {
                look.bind();
                vgl.bind(lgl.program, &v.uniforms, (v.width, v.height));
            }
            gpu.bound = Some(v.id);
        }
        // SAFETY: as above; the ring and the buffer are this view's
        unsafe {
            let base = if let Some(ring) = &mut vgl.ring {
                ring.write(&look.frame)
            } else {
                // Respecifying the store orphans it, so the driver never waits
                // for the GPU to finish reading the old one
                gl::BindBuffer(gl::ARRAY_BUFFER, vgl.height_vbo);
                gl::BufferData(gl::ARRAY_BUFFER, std::mem::size_of_val(&*look.frame) as GLsizeiptr, look.frame.as_ptr().cast(), gl::DYNAMIC_DRAW);
                0
            };
            gl::Clear(gl::COLOR_BUFFER_BIT);
            // Every bar in one draw: four vertices per instance, each its own
            // strip. The base instance picks the ring slot
            gl::DrawArraysInstancedBaseInstance(gl::TRIANGLE_STRIP, 0, 4, look.bar_count as GLsizei, base);
        }
        // Ask for the next callback BEFORE the swap: the request takes effect
        // on the next commit, which the swap provides
        v.surface.frame(qh, FrameCallbackData(v.surface.clone()));
        v.frame_pending = true;
        let mut rects = [0 as egl::Int; render::DAMAGE_BUCKETS * 4];
        let len = match moved {
            Some(n) if n > 0 => {
                // EGL counts rows from the bottom
                for (o, b) in rects.as_chunks_mut::<4>().0.iter_mut().zip(&boxes[..n]) {
                    *o = [b[0], v.height as i32 - b[1] - b[3], b[2], b[3]];
                }
                n * 4
            }
            // EGL reads zero rects as everything, so an empty list can never
            // say nothing changed: the check above skips that frame
            _ => {
                rects[..4].copy_from_slice(&[0, 0, v.width as i32, v.height as i32]);
                4
            }
        };
        v.force_full_damage = false;
        v.prev_frame.copy_from_slice(&look.frame);
        gpu.present(vgl.egl_surface, &rects[..len]);
    }
}

/// `path`'s wallpaper key, hashing each file once per call
fn key_of(path: &std::path::Path, hashed: &mut Vec<(PathBuf, Option<String>)>) -> Option<String> {
    if let Some((_, key)) = hashed.iter().find(|(p, _)| p == path) {
        return key.clone();
    }
    let key = wallpaper::content_key(path);
    hashed.push((path.to_path_buf(), key.clone()));
    key
}

#[cfg(test)]
mod tests;
