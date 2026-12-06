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

/// One raw cava sample as a fraction of full height. The vertex fetch
/// normalises a u16 by 65535, so damage has to use the same divisor
const BAR_UNIT: f32 = 1.0 / 65535.0;

/// Most damage rectangles sent per frame
///
/// Bars are bucketed into columns, one rect per moved bucket rather than one
/// per bar: this many buckets in a row, half as many mirrored, where each
/// bucket sends a band on both sides of the line. Rect COUNT costs a
/// compositor as well as area: measured with an SHM probe, 76 rects covering
/// a quarter of a band cost more than one rect of the same area
const DAMAGE_BUCKETS: usize = 16;
/// Masks a bucket index into range. Cheaper than the bounds check it replaces,
/// and unlike the check it cannot branch or panic inside the per-frame loop
const DAMAGE_MASK: usize = DAMAGE_BUCKETS - 1;
const _: () = assert!(DAMAGE_BUCKETS.is_power_of_two(), "DAMAGE_MASK needs a power of two");

/// `eglSwapBuffersWithDamageKHR`, resolved once
///
/// Plain `eglSwapBuffers` declares the WHOLE surface damaged. Declaring what
/// moved is what the protocol asks of a client
///
/// Measured on a dmabuf surface, same binary A/B'd with CAVAWALL_NO_DAMAGE:
/// neutral, not a win. A dmabuf already IS a texture, so there is no upload to
/// shrink; an SHM client uploads each damaged region and its cost does track
/// damaged area. Check the protocol before trusting any damage measurement:
///     WAYLAND_DEBUG=1 <client> 2>&1 | grep -oE 'wl_shm|zwp_linux_dmabuf_v1'
///
/// Worth keeping: free on both sides here, and the difference between workable
/// and hopeless wherever the surface does go through SHM or over a wire - a
/// VM, software rendering, waypipe
///
/// No GPU work either way. Every bar is still drawn; this changes only what
/// the compositor is told to re-read
type SwapDamageFn = unsafe extern "system" fn(
    egl::EGLDisplay,
    egl::EGLSurface,
    *const egl::Int,
    egl::Int,
) -> egl::Boolean;

/// The extension, or None when the driver lacks it and plain swaps are used
///
/// CAVAWALL_NO_DAMAGE=1 forces full-surface swaps, so both paths can be
/// compared from one binary
fn load_swap_with_damage(display: egl::Display) -> Option<SwapDamageFn> {
    if env::var_os("CAVAWALL_NO_DAMAGE").is_some_and(|v| v != "0") {
        return None;
    }
    let exts = egl.query_string(Some(display), egl::EXTENSIONS).ok()?;
    let exts = exts.to_str().ok()?;
    // KHR and EXT differ only in name; either is fine
    let name = if exts.contains("EGL_KHR_swap_buffers_with_damage") {
        "eglSwapBuffersWithDamageKHR"
    } else if exts.contains("EGL_EXT_swap_buffers_with_damage") {
        "eglSwapBuffersWithDamageEXT"
    } else {
        return None;
    };
    let f = egl.get_proc_address(name)?;
    // SAFETY: eglGetProcAddress returned a pointer for this exact name, whose
    // signature is fixed by the extension spec
    Some(unsafe { std::mem::transmute::<extern "system" fn(), SwapDamageFn>(f) })
}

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
/// cava's own units: deciding on raw bytes keeps f32 unpacking off the path
fn is_silent(frame: &[u8]) -> bool {
    frame
        .as_chunks::<2>()
        .0
        .iter()
        .all(|s| u16::from_le_bytes(*s) <= SILENCE_RAW)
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

/// Connector-name prefixes that mean "the machine's own panel". Everything
/// else - HDMI, DP, DVI, a dock - counts as external and is preferred
///
/// A policy, not a per-machine list: nothing to keep in sync, and it survives
/// the panel's connector being renamed. eDP-1 and eDP-2 have been observed to
/// swap across reboots with no hardware change
const BUILTIN_CONNECTOR_PREFIXES: [&str; 3] = ["eDP", "LVDS", "DSI"];

fn is_builtin_connector(name: &str) -> bool {
    BUILTIN_CONNECTOR_PREFIXES.iter().any(|p| name.starts_with(p))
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

mod dormant;
mod events;
mod gpu;
mod hypr;
mod look;
mod plugin;
mod audio;
mod capture;
mod render;
mod scene;
mod startup;
mod toplevel;
mod view;
mod wayland;

use events::{Clock, Poll, Source};
use render::{bar_band, circle_extent, curve_extent, damage_rects, moved_visibly, pixel_step, reveal_map, surface_map, BarPlacement, DamageMap, DamageShape};

use cavawall::{app_config, control, curve, fatal, say};
use app_config::WallpaperConfig;
use cavawall::math::fma;
use app_config::*;
use std::collections::HashSet;
use cavawall::scheme;
pub mod cli_help;
use cli_help::dispatch;

const VERTEX_SHADER_SRC: &str = include_str!("shaders/vertex_shader.glsl");

const FRAGMENT_SHADER_SRC: &str = include_str!("shaders/fragment_shader.glsl");
const CIRCLE_VERTEX_SHADER_SRC: &str = include_str!("shaders/circle_vertex_shader.glsl");
const CIRCLE_FRAGMENT_SHADER_SRC: &str = include_str!("shaders/circle_fragment_shader.glsl");
const CURVE_VERTEX_SHADER_SRC: &str = include_str!("shaders/curve_vertex_shader.glsl");
const CURVE_FRAGMENT_SHADER_SRC: &str = include_str!("shaders/curve_fragment_shader.glsl");

/// Bar width and stride in NDC, both fixed until a re-exec
///
/// Handed to the vertex shader as uniforms, so a bar's geometry
/// be one instance of a unit quad rather than four vertices in a buffer
fn bar_geometry(bar_count: u32, gap: f32) -> (f32, f32) {
    let bars = bar_count as f32;
    // NDC is 2.0 wide, shared by `bars` bars and `bars - 1` gaps of `gap` bars
    let bar_width = 2.0 / fma(bars - 1.0, gap, bars);
    // Left edge to the next left edge
    (bar_width, bar_width * (1.0 + gap))
}

/// Pixels per logical pixel across an output: its current mode's width, the
/// panel's way round, over its logical width
fn output_scale(mode: (i32, i32), logical_width: i32, transform: wl_output::Transform) -> f64 {
    use wl_output::Transform as T;
    if logical_width <= 0 {
        return 1.0;
    }
    let pixels = if matches!(transform, T::_90 | T::_270 | T::Flipped90 | T::Flipped270) { mode.1 } else { mode.0 };
    f64::from(pixels) / f64::from(logical_width)
}

/// `v` logical pixels in a surface's own, `scale` of them to each
fn to_px(v: u32, scale: f64) -> u32 {
    (f64::from(v) * scale).round() as u32
}

/// `v` of a surface's own pixels in logical ones. Undoes `to_px` exactly at a
/// scale of 1 or more, which the plugin's region and a configure rely on
fn to_logical(v: u32, scale: f64) -> u32 {
    (f64::from(v) / scale).round() as u32
}

/// `[circle]` with every default filled in, so the GL setup and the placement
/// path both read plain values rather than `Option`s
#[derive(Clone, Copy)]
struct CircleGeom {
    /// Surface edge in logical pixels, before it is clamped to the output
    diameter: u32,
    /// Fraction of the radius the bars start at. The hole in the middle
    inner_radius: f32,
    inner_alpha: f32,
    outer_alpha: f32,
    anchor: CircleAnchor,
    /// Distance from the anchored edges, logical pixels
    margin: (u32, u32),
    /// Centre as fractions of the output; overrides anchor and margin
    position: Option<(f32, f32)>,
}

impl CircleGeom {
    /// Top and left margins that put a `d`-wide circle where `anchor` says, on
    /// an output `w` x `h`. Both are what `set_margin` wants alongside an
    /// `Anchor::TOP | Anchor::LEFT` surface
    ///
    /// Centring is computed here rather than left to the compositor, so every
    /// anchor takes the same path
    fn margins_for(&self, d: u32, w: u32, h: u32) -> (i32, i32) {
        let (mx, my) = (self.margin.0 as i32, self.margin.1 as i32);
        let (free_w, free_h) = (w.saturating_sub(d) as i32, h.saturating_sub(d) as i32);
        if let Some((x, y)) = self.position {
            let half = d as f32 * 0.5;
            let left = fma(x, w as f32, -half).round() as i32;
            let top = fma(y, h as f32, -half).round() as i32;
            return (top.clamp(0, free_h), left.clamp(0, free_w));
        }
        let centre_x = free_w / 2;
        let centre_y = free_h / 2;
        let (left, top) = match self.anchor {
            CircleAnchor::Center => (centre_x, centre_y),
            CircleAnchor::Top => (centre_x, my),
            CircleAnchor::Bottom => (centre_x, free_h - my),
            CircleAnchor::Left => (mx, centre_y),
            CircleAnchor::Right => (free_w - mx, centre_y),
            CircleAnchor::TopLeft => (mx, my),
            CircleAnchor::TopRight => (free_w - mx, my),
            CircleAnchor::BottomLeft => (mx, free_h - my),
            CircleAnchor::BottomRight => (free_w - mx, free_h - my),
        };
        // A margin larger than the free space would push the surface off the
        // output, where the compositor clips it and the circle silently
        // half-disappears
        (top.clamp(0, free_h), left.clamp(0, free_w))
    }
}

impl CircleGeom {
    fn from_config(c: Option<&CircleConfig>) -> Self {
        // Clamped here rather than trusted: inner_radius at 1.0 leaves no span
        // for a bar to grow into, and a negative one puts the base outside the
        // surface where it is silently clipped
        Self {
            diameter: c.and_then(|c| c.diameter).unwrap_or(520).max(16),
            inner_radius: c.and_then(|c| c.inner_radius).unwrap_or(0.35).clamp(0.0, 0.95),
            inner_alpha: c.and_then(|c| c.inner_alpha).unwrap_or(1.0).clamp(0.0, 1.0),
            outer_alpha: c.and_then(|c| c.outer_alpha).unwrap_or(1.0).clamp(0.0, 1.0),
            anchor: c.and_then(|c| c.anchor).unwrap_or_default(),
            margin: (
                c.and_then(|c| c.margin_x).unwrap_or(0),
                c.and_then(|c| c.margin_y).unwrap_or(0),
            ),
            position: c
                .and_then(|c| c.position)
                .map(|[x, y]| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))),
        }
    }
}

/// One unit quad in triangle-strip order: top-left, top-right, bottom-left,
/// bottom-right. Each instance is its own strip, so bars cannot run into one
/// another and there is nothing to index
const UNIT_QUAD: [f32; 8] = [0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0];

/// Compile and link the one program this renderer has
///
/// # Panics
///
/// On a compile or link failure, with the driver's log. COMPILE_STATUS is
/// checked per stage: a link log does not name the offending line
/// The bar program's two stages for a mode
const fn shader_sources(mode: Mode) -> (&'static str, &'static str) {
    match mode {
        Mode::Bars => (VERTEX_SHADER_SRC, FRAGMENT_SHADER_SRC),
        Mode::Circle => (CIRCLE_VERTEX_SHADER_SRC, CIRCLE_FRAGMENT_SHADER_SRC),
        // Curve's fragment stage is the circle's plus the occluder test
        Mode::Curve => (CURVE_VERTEX_SHADER_SRC, CURVE_FRAGMENT_SHADER_SRC),
    }
}

fn build_program(mode: Mode, defines: &str) -> u32 {
    // Two programs, one picked at startup. Mode cannot change without a
    // re-exec, so nothing ever calls UseProgram again and the "GL state is set
    // once" invariant holds for both
    let (vert_src, frag_src) = shader_sources(mode);
    link_program(&with_defines(vert_src, defines), &with_defines(frag_src, defines))
}

/// `src` with `defines` after its `#version` line, which must stay first.
/// Features that are off are then absent from the shader, not skipped in it
fn with_defines(src: &str, defines: &str) -> String {
    let (version, rest) = src.split_once('\n').unwrap_or((src, ""));
    format!("{version}\n{defines}{rest}")
}

/// Compile and link one pair of stages.
fn link_program(vert_src: &str, frag_src: &str) -> u32 {
    let vert = compile_shader(gl::VERTEX_SHADER, vert_src, "vertex");
    let frag = compile_shader(gl::FRAGMENT_SHADER, frag_src, "fragment");
    // SAFETY: main() has a current EGL context and loaded GL symbols by here
    unsafe {
        let program = gl::CreateProgram();
        gl::AttachShader(program, vert);
        gl::AttachShader(program, frag);
        gl::LinkProgram(program);
        let mut status: gl::types::GLint = 0;
        gl::GetProgramiv(program, gl::LINK_STATUS, &raw mut status);
        if status != gl::TRUE as gl::types::GLint {
            fatal!("the GPU driver would not link the shaders; please report this with the log:\n{}", program_log(program));
        }
        // The linked program holds everything it needs; left attached, as they
        // were, both stages stay alive for the life of the process
        gl::DetachShader(program, vert);
        gl::DetachShader(program, frag);
        gl::DeleteShader(vert);
        gl::DeleteShader(frag);
        program
    }
}

/// Compile one stage straight from a `&str`: glShaderSource takes an explicit
/// length, so the `CString` only added a NUL the driver was told to ignore
fn compile_shader(kind: gl::types::GLenum, src: &str, what: &str) -> u32 {
    // SAFETY: as build_program; `src` outlives the ShaderSource call
    unsafe {
        let shader = gl::CreateShader(kind);
        gl::ShaderSource(
            shader,
            1,
            &src.as_ptr().cast::<gl::types::GLchar>(),
            &(src.len() as gl::types::GLint),
        );
        gl::CompileShader(shader);
        let mut status: gl::types::GLint = 0;
        gl::GetShaderiv(shader, gl::COMPILE_STATUS, &raw mut status);
        if status != gl::TRUE as gl::types::GLint {
            let mut len: gl::types::GLint = 0;
            gl::GetShaderiv(shader, gl::INFO_LOG_LENGTH, &raw mut len);
            fatal!(
                "the GPU driver would not compile the {what} shader; please report this with the log:\n{}",
                read_log(len, |n, written, buf| gl::GetShaderInfoLog(shader, n, written, buf))
            );
        }
        shader
    }
}

fn program_log(program: u32) -> String {
    // SAFETY: live program name, current context
    unsafe {
        let mut len: gl::types::GLint = 0;
        gl::GetProgramiv(program, gl::INFO_LOG_LENGTH, &raw mut len);
        read_log(len, |n, written, buf| gl::GetProgramInfoLog(program, n, written, buf))
    }
}

/// Drain an info log. Lossy and truncated to what was actually written: this
/// only runs on the way to a panic, so a short write must not turn a compile
/// error into an unrelated UTF-8 one
unsafe fn read_log(
    len: gl::types::GLint,
    get: impl Fn(GLsizei, *mut GLsizei, *mut gl::types::GLchar),
) -> String {
    let mut buf = vec![0u8; len.max(0) as usize];
    let mut written: GLsizei = 0;
    get(len, &raw mut written, buf.as_mut_ptr().cast());
    buf.truncate(written.max(0) as usize);
    String::from_utf8_lossy(&buf).into_owned()
}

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

/// What a re-exec does with the CAVAWALL_OUTPUT pin
#[derive(Clone, Copy)]
enum Pin<'a> {
    Keep,
    Set(&'a str),
    Clear,
}

/// Kill and reap cava before replacing our image, because exec keeps the PID
/// and therefore keeps the children: the outgoing cava stays OUR child, the
/// incoming image has no handle on it and never waits for it, and nothing else
/// will ever collect it. Measured: eight bar-count changes left seven
/// <defunct> cava
///
/// SIGKILL rather than SIGTERM: cava owns no surface, no files and no cleanup
/// worth waiting on, and it has to be gone before the exec
/// Reap whatever children have exited: exec keeps them ours, so a zombie
/// would outlive the image that started it
fn reap_children() {
    // SAFETY: waitpid with a null status pointer only reaps
    while unsafe { libc::waitpid(-1, ptr::null_mut(), libc::WNOHANG) } > 0 {}
}

/// Become this program again: same pid, same argv, the environment carried
/// over with the pin applied and `set` added. Returns only if the exec failed
///
/// The new environment goes to execve rather than through set_var: GL driver
/// and notify threads may be alive here, and set_var under them is UB
fn exec_self(pin: Pin, set: &[(&str, &str)]) -> std::io::Error {
    // argv[0] before current_exe(): the service and `cavawall start` exec us
    // by absolute path, and after a `cargo install` over a running instance
    // /proc/self/exe reads back as "<path> (deleted)", which will not exec.
    // Both are checked for existence so neither can hand over a dead path;
    // the binary's own directory or PATH is the last resort, as for a bare name
    let program: Option<PathBuf> = env::args_os()
        .next()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.exists())
        .or_else(|| env::current_exe().ok().filter(|p| p.exists()))
        .or_else(cavawall::daemon);
    let args: Vec<CString> = env::args_os()
        .filter_map(|a| CString::new(a.as_os_str().as_bytes()).ok())
        .collect();
    // The lock goes through the exec open, so no moment passes without it
    let lock = startup::LOCK_FD.load(Ordering::Relaxed);
    let lock_text = lock.to_string();
    let handed = (lock >= 0).then_some(("CAVAWALL_LOCK_FD", lock_text.as_str()));
    // The next image is this instance carrying on, not a new start
    let pinned = if let Pin::Set(o) = pin { Some(("CAVAWALL_OUTPUT", o)) } else { None };
    let added: Vec<(&str, &str)> = std::iter::once(("CAVAWALL_REEXEC", "1")).chain(pinned).chain(handed).chain(set.iter().copied()).collect();
    let envs: Vec<CString> = env::vars_os()
        .filter(|(k, _)| {
            !added.iter().any(|(a, _)| k == a) && (matches!(pin, Pin::Keep) || k != "CAVAWALL_OUTPUT")
        })
        .map(|(k, v)| (k.into_vec(), v.into_vec()))
        .chain(added.iter().map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec())))
        .filter_map(|(mut kv, v)| {
            kv.push(b'=');
            kv.extend(v);
            CString::new(kv).ok()
        })
        .collect();
    let Some(prog) = program.and_then(|p| CString::new(p.into_os_string().into_vec()).ok()) else {
        return std::io::Error::new(std::io::ErrorKind::NotFound, "no path to this program");
    };
    let nul_terminated = |v: &[CString]| v.iter().map(|a| a.as_ptr()).chain([ptr::null()]).collect::<Vec<_>>();
    let (argv, envp) = (nul_terminated(&args), nul_terminated(&envs));
    close_on_exec();
    // SAFETY: flag changes on the lock's own descriptor, then the exec; every
    // pointer is a live CString and both arrays end in NULL
    unsafe {
        if lock >= 0 {
            libc::fcntl(lock, libc::F_SETFD, 0);
        }
        libc::execve(prog.as_ptr(), argv.as_ptr(), envp.as_ptr());
    }
    let err = std::io::Error::last_os_error();
    // Still this image: children it starts must not hold the lock open
    if lock >= 0 {
        // SAFETY: as above
        unsafe { libc::fcntl(lock, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    err
}

/// Every descriptor past stderr closes on exec. The GPU driver opens a render
/// node without O_CLOEXEC, so each re-exec otherwise carried one more into the
/// next image, holding whatever was imported through it (measured: four
/// reloads, seven open `renderD129`). Flagged rather than closed, so the
/// driver keeps working if the exec fails
fn close_on_exec() {
    // SAFETY: only flags descriptors; nothing is closed until the exec
    if unsafe { libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_CLOEXEC as libc::c_int) } == 0 {
        return;
    }
    // Before Linux 5.11: one at a time
    let Ok(fds) = fs::read_dir("/proc/self/fd") else { return };
    for fd in fds.flatten().filter_map(|e| e.file_name().to_str()?.parse::<libc::c_int>().ok()).filter(|&fd| fd > 2) {
        // SAFETY: F_SETFD on a descriptor that may have closed since the
        // listing only fails with EBADF
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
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
            self.reexec_with(Pin::Keep, &[]);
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
        let key = curve::current_wallpaper().and_then(|w| curve::content_key(&w));
        let own = self.looks.first().is_some_and(|l| l.own_settings);
        if key != self.wallpaper_key && (own || self.has_settings(key.as_deref())) {
            if debug_enabled() {
                say!("wallpaper changed {:?} -> {key:?}, restarting", self.wallpaper_key);
            }
            self.reexec();
        }
        self.wallpaper_key = key;
    }

    /// Answer one client. Orders that replace or end the process do not return
    fn serve_control(&mut self, stream: &std::os::unix::net::UnixStream) {
        use control::{Request, Response};
        // This runs on the render thread: a client that connects and never
        // writes would otherwise stop drawing and SIGTERM handling with it.
        // Accepted sockets do not inherit the listener's O_NONBLOCK
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(control::SERVE_TIMEOUT));
        let _ = stream.set_write_timeout(Some(control::SERVE_TIMEOUT));
        let Some(req) = control::read_request(stream) else {
            control::write_response(stream, &Response::err("unparseable request"));
            return;
        };
        match req {
            Request::Status => control::write_response(stream, &Response::ok(Some(self.status()))),
            // Answer before acting: re-exec never comes back to write one
            Request::Move { output } => {
                control::write_response(stream, &Response::ok(None));
                self.reexec_with(output.as_deref().map_or(Pin::Clear, Pin::Set), &[]);
            }
            Request::Refresh => {
                control::write_response(stream, &Response::ok(None));
                self.act_on(scheme::Changed { scheme: true, wallpaper: true, ..Default::default() });
            }
            Request::Stop => {
                control::write_response(stream, &Response::ok(None));
                self.clear_and_exit("asked to stop");
            }
            // Bars, mode and curve are all sampled at startup, so re-reading
            // config means running again - the same file, never PATH
            Request::Reload => {
                control::write_response(stream, &Response::ok(None));
                self.reexec();
            }
        }
    }

    /// Everything `cavawall status` shows. The top level describes the first
    /// view, as it did when there was only ever one; `views` has them all
    fn status(&self) -> serde_json::Value {
        let first = self.views.first();
        let look = first.map_or_else(|| self.looks.first(), |v| self.looks.get(v.look));
        let presenter = |v: &view::View| if v.link.is_some() { "hyprland plugin" } else { "surface" };
        let views: Vec<serde_json::Value> = self
            .views
            .iter()
            .map(|v| {
                let l = &self.looks[v.look];
                serde_json::json!({
                    "output": v.output,
                    "wallpaper": l.key,
                    "mode": l.mode,
                    "bars": l.bar_count,
                    "output_size": v.placed_size,
                    "scale": v.scale,
                    "surface_px": [v.width, v.height],
                    "presenter": presenter(v),
                    "monitor_dark": v.dark,
                })
            })
            .collect();
        let (placement, skip, own) = match &self.placement {
            Placement::One => ("one", None, None),
            Placement::All { skip, own_looks } => ("all", Some(skip), Some(if *own_looks { "wallpaper" } else { "same" })),
        };
        serde_json::json!({
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "exe": std::env::current_exe().ok().map(|p| p.display().to_string()),
            "config": self.config_path.display().to_string(),
            "mode": look.map(|l| l.mode),
            "outputs_mode": placement,
            "output_settings": own,
            "skip_outputs": skip,
            "pinned_output": self.pinned_output,
            "placed_on": first.map(|v| &v.output),
            "covered": self.covered,
            "outputs": self.output_state.outputs().filter_map(|o| self.output_state.info(&o)?.name).collect::<Vec<_>>(),
            "on_fullscreen": self.on_fullscreen,
            "output_size": first.map(|v| v.placed_size),
            // Surface pixels per logical one: above 1 only when sharp on a scaled monitor
            "scale": first.map_or(1.0, |v| v.scale),
            "surface_px": first.map(|v| [v.width, v.height]),
            "bars": look.map(|l| l.bar_count),
            "bars_from": look.map(|l| &l.bars_from),
            "palette": look.map(|l| l.palette_from),
            "path_palettes": look.map(|l| l.palettes.len() - 1),
            "framerate": self.framerate,
            // The look whose rate every engine runs at
            "framerate_from": self.looks.iter().find(|l| l.framerate == self.framerate).map(|l| l.framerate_from),
            "parked": self.idle,
            "asleep": self.audio.asleep(),
            "capturing": self.audio.capturing(),
            "presenter": first.map_or("surface", presenter),
            "monitor_dark": first.is_some_and(|v| v.dark),
            "plugin": self.plugin_presence.describe(self.plugin_socket.as_deref()),
            "plugin_socket": self.plugin_socket,
            "plugin_file": self.plugin_file(),
            "disabled": false,
            "curve_key": look.and_then(|l| l.key.as_ref()),
            "views": views,
        })
    }

    /// Start over: a new bar count, wallpaper or config cannot be applied in
    /// place. exec keeps the PID, so the service sees its main process carry
    /// on and there is never a moment with zero or two instances
    fn reexec(&mut self) {
        self.reexec_with(Pin::Keep, &[]);
    }

    /// `reexec`, doing what `pin` says with CAVAWALL_OUTPUT and adding `set`
    /// to the environment
    fn reexec_with(&mut self, pin: Pin, set: &[(&str, &str)]) {
        // On exec our Wayland connection closes exactly as it would on a kill
        self.clear_surfaces();
        reap_children();
        let err = exec_self(pin, set);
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

    /// View `i`'s monitor went dark or lit again. Nothing drawn there shows
    /// while dark, so it draws nothing, and capture waits once every one is
    fn monitor_shows(&mut self, i: usize, on: bool) {
        let v = &mut self.views[i];
        if v.dark != on {
            return;
        }
        v.dark = !on;
        if on {
            // What is on screen there is as old as the moment it went dark
            v.force_full_damage = true;
            v.redraw = true;
        }
        if debug_enabled() {
            say!("{} is {}", v.output, if on { "on" } else { "off" });
        }
        self.sync_capture();
    }

    /// The compositor says view `id`'s monitor turned on or off
    pub fn power_changed(&mut self, id: u32, on: bool) {
        if let Some(i) = self.views.iter().position(|v| v.id == id) {
            self.monitor_shows(i, on);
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
        self.reexec_with(Pin::Keep, &[("CAVAWALL_PLUGIN_LEFT", why.as_str())]);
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
    fn on_clock(&self) -> bool {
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
            l.frame.copy_from_slice(&self.audio.frame(l.engine)[..l.frame.len()]);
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

    /// Rank a connected output; lower wins, None means not eligible at all.
    /// A pin excludes everything else outright: when `cavawall move eDP-1`
    /// names a monitor, falling back to another would defeat the point
    fn output_rank(&self, name: &str) -> Option<u8> {
        if self.on_fullscreen == FullscreenPolicy::Move && self.covered.contains(name) {
            return None;
        }
        match &self.pinned_output {
            Some(pin) => (pin == name).then_some(0),
            None => Some(u8::from(is_builtin_connector(name))),
        }
    }

    /// The one output to be on, out of everything connected. Ties break on
    /// name, so two externals never swap between calls
    fn choose_output(&self) -> Option<(wl_output::WlOutput, OutputInfo, String)> {
        self.output_state
            .outputs()
            .filter_map(|o| {
                let info = self.output_state.info(&o)?;
                // No logical size yet: the compositor has not finished
                // describing it, and set_size would have nothing to work from
                info.logical_size?;
                let name = info.name.clone()?;
                let rank = self.output_rank(&name)?;
                Some((rank, name, o, info))
            })
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
            .map(|(_, name, o, info)| (o, info, name))
    }

    /// The look for `output` in own-look mode, from its wallpaper. None when
    /// that wallpaper has cavawall off, or needs a look startup did not make,
    /// which `restart` then says
    fn look_on(&mut self, output: &str, restart: &mut bool) -> Option<usize> {
        let known = self.shown_keys.iter().find(|(n, _)| n == output).map(|(_, k)| k.clone());
        let key = known.unwrap_or_else(|| {
            let key = cavawall::wallpaper::shown().on(output).and_then(curve::content_key);
            self.shown_keys.push((output.to_owned(), key.clone()));
            key
        });
        if let Some(i) = self.looks.iter().position(|l| l.key == key) {
            return Some(i);
        }
        let k = key.as_deref()?;
        if self.off_keys.contains(k) {
            return None;
        }
        if WallpaperConfig::load(&self.config_dir, k).ok().flatten().is_some_and(|w| w.is_disabled()) {
            self.off_keys.insert(k.to_owned());
            return None;
        }
        *restart = true;
        None
    }

    /// Every output to draw on, and the look each draws
    fn targets(&mut self, restart: &mut bool) -> Vec<(wl_output::WlOutput, OutputInfo, String, usize)> {
        if matches!(self.placement, Placement::One) {
            let paused = |name: &String| self.on_fullscreen == FullscreenPolicy::Pause && self.covered.contains(name);
            return self.choose_output().filter(|(_, _, name)| !paused(name)).map(|(o, info, name)| (o, info, name, 0)).into_iter().collect();
        }
        let own_looks = matches!(self.placement, Placement::All { own_looks: true, .. });
        // Owned before looks are found, which may read wallpapers into self
        #[expect(clippy::needless_collect, reason = "look_on borrows self mutably, which the output list borrows")]
        let candidates: Vec<(wl_output::WlOutput, OutputInfo, String)> = self
            .output_state
            .outputs()
            .filter_map(|o| {
                let info = self.output_state.info(&o)?;
                info.logical_size?;
                let name = info.name.clone()?;
                let Placement::All { skip, .. } = &self.placement else { return None };
                // A covered monitor hides on its own whatever the policy says
                // to do elsewhere: every other one is drawn on already
                let covered = self.on_fullscreen != FullscreenPolicy::Ignore && self.covered.contains(&name);
                (!skip.contains(&name) && !covered).then_some((o, info, name))
            })
            .collect();
        candidates
            .into_iter()
            .filter_map(|(o, info, name)| {
                let look = if own_looks { self.look_on(&name, restart)? } else { 0 };
                Some((o, info, name, look))
            })
            .collect()
    }

    /// Re-run the output policy against what is connected right now, and make
    /// the views match. Every OutputHandler callback funnels here, so they
    /// cannot drift apart
    fn retarget(&mut self, qh: &QueueHandle<Self>) {
        let mut restart = false;
        let wanted = self.targets(&mut restart);
        if restart {
            say!("a monitor shows a wallpaper with settings startup did not read; starting over");
            self.reexec();
        }
        // Gone, or changed under the view: a layer surface belongs to the
        // output it was made for, so a move or a resize is a rebuild
        let mut i = 0;
        while i < self.views.len() {
            let v = &self.views[i];
            let keep = wanted.iter().any(|(_, info, name, look)| {
                name == &v.output && *look == v.look && info.logical_size == Some(v.placed_size) && (self.sharp_scale(info) - v.scale).abs() < f64::EPSILON
            });
            if keep {
                i += 1;
            } else {
                self.remove_view(i);
            }
        }
        for (output, info, name, look) in wanted {
            if !self.views.iter().any(|v| v.output == name) {
                self.add_view(qh, &output, &info, name, look);
            }
        }
        if self.views.is_empty() && self.startup_settled {
            say!("nothing to show on: {}", if self.covered.is_empty() { "no usable output" } else { "covered by fullscreen" });
        }
        self.sync_capture();
    }

    /// Surface pixels per logical one on `info`: the monitor's own when it is
    /// scaled up and `sharp` is on, else 1 and the compositor scales the surface
    fn sharp_scale(&self, info: &OutputInfo) -> f64 {
        let (Some((logical, _)), Some(mode)) = (info.logical_size, info.modes.iter().find(|m| m.current)) else { return 1.0 };
        let scale = output_scale(mode.dimensions, logical, info.transform);
        if self.sharp && self.viewporter.is_some() && scale > 1.0 { scale } else { 1.0 }
    }

    /// Build a layer surface on `output` for look `look` and start drawing
    /// there
    fn add_view(&mut self, qh: &QueueHandle<Self>, output: &wl_output::WlOutput, info: &OutputInfo, name: String, look: usize) {
        let Some(logical) = info.logical_size else { return };
        let scale = self.sharp_scale(info);
        if debug_enabled() {
            say!("placing on {name} ({}x{}, drawn at scale {scale:.3})", logical.0, logical.1);
        }
        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(qh, surface.clone(), Layer::Bottom, Some("cavawall"), Some(output));
        // Empty input region: a wallpaper must never take pointer focus. It
        // has copy semantics, so it may drop once committed
        let input_region = Region::new(&self.compositor).ok();
        if let Some(r) = &input_region {
            layer.set_input_region(Some(r.wl_region()));
        }
        let id = self.next_view;
        self.next_view += 1;
        let mut v = view::View::new(id, name, look, &self.looks[look], (surface, layer), logical, scale);
        // Sharp, the buffer is the monitor's own pixels and this lays it over
        // the logical size the compositor places the surface at
        if scale > 1.0 {
            v.viewport = self.viewporter.as_ref().map(|vp| vp.get_viewport(&v.surface, qh, wayland::ViewData));
        }
        v.lay_out(&self.looks[look]);
        drop(input_region);
        v.power = self.power_manager.as_ref().map(|m| m.get_output_power(output, qh, wayland::PowerData(id)));
        if let Some(gpu) = &mut self.gpu {
            // SAFETY: a context is current whenever there is a Gpu
            let vgl = unsafe { view::ViewGl::new(gpu, &v.surface, (v.width, v.height), &self.looks[look]) };
            gpu.adopt(id, vgl.egl_surface);
            gpu.bound = None;
            v.gl = Some(vgl);
        }
        if self.through_plugin {
            let link = self.spare_link.take().map_or_else(
                || match self.plugin_socket.as_deref().map(plugin::open) {
                    Some((Some(link), _)) => Ok(link),
                    Some((None, presence)) => Err(presence.describe(self.plugin_socket.as_deref())),
                    None => Err("no socket".to_owned()),
                },
                Ok,
            );
            match link {
                Ok(link) => {
                    if self.poll.add(link.fd(), Source::Plugin).is_err() {
                        self.plugin_left(Some("cannot watch the connection".to_owned()));
                    }
                    v.link = Some(link);
                }
                Err(why) => self.plugin_left(Some(why)),
            }
        }
        // A fresh surface carries no frame callback and nothing parked. The
        // configure this commit provokes is what starts it drawing
        self.idle = self.audio.asleep();
        self.silent_frames = 0;
        self.views.push(v);
    }

    /// Take view `i` off its monitor
    fn remove_view(&mut self, i: usize) {
        let v = self.views.remove(i);
        if let Some(link) = &v.link {
            link.hide();
            self.poll.remove(link.fd());
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.leave(v.id);
            gpu.bound = None;
            if let Some(vgl) = v.gl {
                // SAFETY: a context is current, on another surface
                unsafe { vgl.destroy(gpu) };
            }
        }
        if let Some(viewport) = v.viewport {
            viewport.destroy();
        }
        if let Some(power) = v.power {
            power.destroy();
        }
        // Unmapped first, so the compositor repaints what it covered; the
        // role object goes before its wl_surface, which SCTK's drop does
        v.surface.attach(None, 0, 0);
        v.surface.commit();
        drop(v.layer);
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
        // The compositor draws: hand over the heights, and the next frame is
        // owed at once, with no callback to wait for
        if let Some(link) = &mut v.link {
            link.frame(&look.frame);
            v.prev_frame.copy_from_slice(&look.frame);
            v.force_full_damage = false;
            v.redraw = true;
            return;
        }
        // Made here rather than per configure: Hyprland sends them in pairs
        let mask = if v.mask_owed && v.gl.as_ref().is_some_and(|g| g.mask_texture != 0) { v.mask(look) } else { None };
        v.mask_owed = false;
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
                gl::BufferData(gl::ARRAY_BUFFER, look.frame.len() as GLsizeiptr, look.frame.as_ptr().cast(), gl::DYNAMIC_DRAW);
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
        let mut rects = [0 as egl::Int; DAMAGE_BUCKETS * 4];
        // DamageMap buckets a bar by its x column, which only means anything
        // when bars are a row; a circle or a curve declares the surface
        let len = match gpu.swap_damage {
            Some(_) if !v.force_full_damage && look.mode == Mode::Bars => damage_rects(&look.frame, &v.prev_frame, &v.damage_map, &mut rects),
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
    let key = curve::content_key(path);
    hashed.push((path.to_path_buf(), key.clone()));
    key
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
