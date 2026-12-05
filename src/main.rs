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

use core::ffi;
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
mod hypr;
mod plugin;
mod audio;
mod capture;
mod render;
mod startup;
mod toplevel;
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
const MASK_VERTEX_SHADER_SRC: &str = include_str!("shaders/mask_vertex_shader.glsl");
const MASK_FRAGMENT_SHADER_SRC: &str = include_str!("shaders/mask_fragment_shader.glsl");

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

/// The fields every frame touches come first and in this order, so they
/// share a few cache lines; repr(C) keeps the order as written
#[repr(C)]
struct AppState {
    /// A frame has arrived since the last draw
    fresh: bool,
    /// A frame is owed: a callback arrived or a configure changed the surface.
    /// Drawn from `tick()`, never inside Wayland dispatch - a swap there reads
    /// the socket and refills the queue, so dispatch never returns while
    /// audio plays and every other source starves
    redraw: bool,
    /// A frame callback has been requested and not yet received
    frame_pending: bool,
    /// Parked: silent, not committing, waiting for audio on the idle tick
    idle: bool,
    /// Capture stopped while nothing can be shown
    audio_paused: bool,
    /// The plugin says its monitor is off, so capture waits
    monitor_dark: bool,
    stalled: bool,
    /// Next frame must declare everything: the previous heights describe a
    /// different surface, or every pixel changed for a reason bar heights do
    /// not capture - a new palette, a resize, coming back from parked
    force_full_damage: bool,
    /// The compositor's socket may wake the loop: see `wants_compositor`
    compositor_armed: bool,
    /// A configure changed the scene, which goes to the plugin once the
    /// compositor's batch is all in
    scene_owed: bool,
    /// Startup-only, like the bar count: the two modes are different programs
    /// with different uniforms and different surface geometry
    mode: Mode,
    /// Raw height change that moves a bar a whole pixel; smaller changes are
    /// not drawn. Rebuilt with `damage_map`
    pixel_step: u16,
    /// Drawing handed to the Hyprland plugin, and the GLSL ES sources it
    /// compiles; None draws on this process's own surface
    link: Option<plugin::Link>,
    es_sources: Option<(String, String)>,
    /// Why frames do or do not go through the plugin, and where it listens,
    /// for `status`
    plugin_presence: plugin::Presence,
    plugin_socket: Option<std::path::PathBuf>,
    /// Frames made in a row while the last drawn one's callback was still
    /// out, and whether that has paused capture until it comes
    unanswered: u32,
    silent_frames: u32,
    width: u32,
    height: u32,
    bar_count: u32,
    clock: Clock,
    /// One raw cava frame, reused. It is also the whole per-frame vertex
    /// payload: everything else about a bar is a uniform or gl_InstanceID
    cava_buffer: Box<[u8]>,
    /// The frame on screen, for the damage comparison and to skip a frame
    /// that would draw the same pixels
    prev_frame: Box<[u8]>,
    /// The per-bar heights, persistently mapped; None on a context too old
    /// for it, where each frame respecifies the buffer instead
    ring: Option<HeightRing>,
    /// None when the driver has no swap-with-damage extension; then every frame
    /// declares the whole surface, exactly as before
    swap_damage: Option<SwapDamageFn>,
    egl_display: egl::Display,
    egl_surface: egl::Surface,
    /// Kept because event_loop.run's callback hands back only &mut AppState,
    /// and `tick()` draws, which requests frame callbacks
    qh: QueueHandle<Self>,
    surface: WlSurface,
    /// Name of the output we currently have a mapped surface on. None means
    /// nothing is drawn: either no output has been chosen yet, or the one we
    /// were on went away
    placed_on: Option<String>,
    /// Every descriptor the loop sleeps on, and when the next frame is due
    poll: Poll,
    /// Capture and cava's analysis, in process
    audio: audio::Audio,
    registry_state: RegistryState,
    output_state: OutputState,
    layer_shell: LayerShell,
    layer_surface: LayerSurface,
    wl_egl_surface: WlEglSurface,
    egl_config: egl::Config,
    egl_context: egl::Context,
    /// The per-instance height buffer draw() streams into. The program, vertex
    /// array and static quad need no handle: bound once at startup, never
    /// rebound. The SSBO is the other exception - the palette is re-uploaded
    height_vbo: u32,
    /// Kept so the palette can be re-uploaded in place
    gradient_colors_ssbo: u32,
    /// Every palette in upload order, each already in gradient order: the
    /// wallpaper's first, then each curve path's own
    palettes: Box<[Vec<ConfigColor>]>,
    /// Where each palette sits in the SSBO, which every bar of a path with
    /// its own palette is told, through `palette_ssbo`; 0 when no path has one
    palette_slots: Box<[PaletteSlot]>,
    palette_ssbo: u32,
    /// The wallpaper's own palette or config.toml's, for `status`
    palette_from: &'static str,
    /// `[scheme] colors`, and some stop has a role to follow
    follow_colors: bool,
    /// None when neither the palette nor the bar count follows the shell
    watch: Option<scheme::Watch>,
    /// Bar geometry in NDC, kept so the damage map can be rebuilt on a resize
    bar_width: f32,
    bar_stride: f32,
    /// Bar-to-pixel mapping, rebuilt only when the surface size changes
    damage_map: DamageMap,
    /// What a moved tip changes besides itself, fixed by the compiled styles
    damage_shape: DamageShape,
    /// Byte size of `heights`, for the per-frame upload. Constant, so it is not
    /// re-derived from the slice every frame
    frame_bytes: GLsizeiptr,
    /// Where the row goes in bars mode
    bars_at: BarPlacement,
    /// Which config file this instance read, for `status`, and the directory
    /// holding it and `wallpapers/`
    config_path: PathBuf,
    config_dir: PathBuf,
    /// Where `bar_count` came from, for `status`: the figure, the wallpaper,
    /// the shell or config, after a curve's own path counts
    bars_from: String,
    /// cava's rate, and whether the wallpaper's file or config.toml set it
    framerate: u32,
    framerate_from: &'static str,
    /// The shared count came from the shell's setting, so a change there
    /// re-execs. False whenever something more specific set it
    bars_follow_shell: bool,
    /// That shared count: what a new setting in the shell is compared with
    bars_pool: u32,
    circle: CircleGeom,
    /// Curve mode only. Kept so the bars can be rebuilt in configure: normals
    /// are perpendicular in PIXEL space, which depends on the output's aspect
    /// ratio, and that is not known until a surface is configured
    curve_paths: Box<[curve::PathSpec]>,
    path_ssbo: u32,
    width_ssbo: u32,
    /// Every bar, built when an output is chosen and uploaded on the next
    /// configure, refilled in place so a placement keeps the allocation. The
    /// bars depend on the OUTPUT's shape, since normals are perpendicular in
    /// pixel space and the crop follows the output's aspect, so a configure
    /// that only resizes the surface does not change them
    curve_bars: Vec<curve::Bar>,
    /// Occluders as authored, in IMAGE coordinates; index i is mask bit 1 << i.
    /// Where they land depends on how the wallpaper crops onto the output, so
    /// they are rasterised only once one is known
    occluders: Box<[curve::Occluder]>,
    /// The bits every bar tests: only those occluders can cut the surface
    common_mask: u16,
    /// Rasterises the occluders; None when there are none
    mask: Option<MaskPass>,
    /// How high the occluders every bar tests reach, in output coordinates.
    /// Kept so the bounding box can stop where nothing is visible below
    curve_horizon: Vec<f32>,
    /// Scratch for occluder_floor, and the mask's triangles: kept between
    /// placements like the two above
    horizon_scratch: Vec<f32>,
    mask_tris: Vec<curve::MaskVertex>,
    curve_fit: FitMode,
    /// The wallpaper this instance was started for, and whether it had
    /// settings of its own. With a look at the new wallpaper's file they
    /// answer the only question a wallpaper change asks: would this still
    /// draw the same thing?
    curve_key: Option<String>,
    own_settings: bool,
    /// Wallpapers with a curve still in config.toml rather than a file
    legacy_curves: HashSet<String>,
    /// The bar VAO and program. Bound at startup; kept so the mask pass can
    /// hand the pipeline back after rasterising the occluders
    vao: u32,
    program: u32,
    /// The wallpaper's pixel size, when its format could be read
    curve_image: Option<(u32, u32)>,
    /// Where the curve surface sits on the output, in output pixels:
    /// (left, top, width, height). None means the whole output
    curve_box: Option<(u32, u32, u32, u32)>,
    /// Output size, which stops being `width`/`height` the moment the surface
    /// is smaller than the output it is on
    curve_output: (u32, u32),
    /// Output width over height. Normals are unit length in pixels, and NDC
    /// stretches x by this
    aspect_location: gl::types::GLint,
    /// Sizes in pixels for the rounded tips; -1, so ignored, when rounding
    /// is compiled out
    surface_px_location: gl::types::GLint,
    output_px_location: gl::types::GLint,
    /// Where the surface's top left sits on the output, logical pixels
    surface_origin: (u32, u32),
    /// The reveal image's size when bars show one, for the crop that maps a
    /// fragment to its texel
    reveal_size: Option<(u32, u32)>,
    reveal_map_location: gl::types::GLint,
    /// Kept because the matte tone follows the palette, which a live scheme
    /// can change under us
    matte_color_location: gl::types::GLint,
    path_scale_location: gl::types::GLint,
    path_offset_location: gl::types::GLint,
    /// Only read to restore the clear colour if a re-exec fails; it is set once
    /// at startup now rather than per frame
    background_color: [f32; 4],
    /// Explicit output pin: CAVAWALL_OUTPUT, else the config's
    /// preferred_output. None means choose automatically - an external
    /// monitor if one is connected, the built-in panel otherwise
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
    /// Logical size that surface was built for, so an unrelated output
    /// property change does not tear it down and rebuild it for nothing
    placed_size: Option<(i32, i32)>,
    /// Surface pixels per logical one: the monitor's own when drawing sharp,
    /// else 1
    scale: f64,
    /// `general.sharp`; without a viewporter too, the compositor scales a
    /// logical buffer
    sharp: bool,
    viewporter: Option<wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter>,
    viewport: Option<wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport>,
    /// False until the startup roundtrip has enumerated every output. Outputs
    /// are announced one at a time, so acting on the first one to arrive meant
    /// placing on the laptop panel and then moving to the external monitor a
    /// moment later - a visible flash of bars on the wrong screen at login
    startup_settled: bool,
    compositor: CompositorState,
    /// Same reason, for the roundtrip in clear_and_exit and reexec
    conn: Connection,
}

impl AppState {
    /// Paint one fully transparent frame and commit it before exiting, so the
    /// compositor is left with a clean surface rather than our last set of
    /// bars. Without this a hard kill leaves that frame visible on the
    /// background until something else forces a repaint
    fn clear_and_exit(&self, why: &str) -> ! {
        self.clear_and_exit_with(why, 0)
    }

    /// `code` 1 has systemd's Restart=on-failure start us again
    fn clear_and_exit_with(&self, why: &str, code: i32) -> ! {
        say!("stopping: {why}");
        cavawall::log::exited(why);
        cavawall::notify::send(NotifyEvent::Stop, &format!("stopped: {why}"));
        self.clear_surface();
        control::unbind();
        std::process::exit(code);
    }

    /// Present one transparent frame and wait for it to reach the compositor.
    /// Hyprland does not reliably repaint under a layer surface that just
    /// vanishes, so leaving without this burns the last bars onto the wallpaper
    ///
    /// Nothing to clear when unplaced: the surface was closed or never mapped
    fn clear_surface(&self) {
        // The plugin clears when its socket closes, at exit; the surface was
        // never shown
        if self.placed_on.is_none() || self.link.is_some() {
            return;
        }
        unsafe {
            gl::ClearColor(0.0, 0.0, 0.0, 0.0);
            gl::Clear(gl::COLOR_BUFFER_BIT);
        }
        let _ = egl.swap_buffers(self.egl_display, self.egl_surface);
        // Round-trip so the commit reaches the compositor before our objects
        // are destroyed
        let _ = self.conn.roundtrip();
    }

    /// Act on the external watches: a new palette, a new bar count or a new
    /// wallpaper. An event source, so this runs only when a file changed
    ///
    /// Unplaced is fine: a context is always current, on the last surface if
    /// not a live one, and clear_surface skips the clear when nothing is shown.
    /// It has to drain regardless - the source is level-triggered
    pub fn poll_external(&mut self) {
        let changed = self.watch.as_mut().map_or_default(scheme::Watch::take);
        self.act_on(changed);
    }

    /// What poll_external does with a set of changes; `cavawall refresh`
    /// comes here directly
    fn act_on(&mut self, changed: scheme::Changed) {
        // Ordered so the common case (nothing changed) never reaches
        // debug_enabled(). The watch is otherwise unobservable from outside
        if (changed.scheme || changed.shell || changed.wallpaper || changed.plugin) && debug_enabled() {
            say!(
                "watch fired scheme={} shell={} wallpaper={} plugin={}",
                changed.scheme, changed.shell, changed.wallpaper, changed.plugin
            );
        }
        // Whatever the link was, it went to the plugin before this one. A
        // fresh start connects, and leaves the surface unmapped
        if changed.plugin {
            say!("the Hyprland plugin loaded; starting over to draw through it");
            self.reexec();
        }
        // Bars first: a changed count re-execs, which re-reads the scheme on the
        // way up anyway, so resolving colours before that would be thrown away
        //
        // Only when the running count came from the shell. A curve, a circle or
        // a wallpaper that names its own count wins over it, and comparing
        // against the shell anyway would re-exec on every settings change
        if changed.shell && self.bars_follow_shell {
            // Every settings change rewrites the whole of shell.json, so most
            // wake-ups here are about something else. Compare before acting:
            // an unrelated toggle must not restart the visualiser
            if scheme::bar_count().is_some_and(|n| n != self.bars_pool) {
                self.reexec();
            }
        }
        // Same reasoning as the bar count, and the same answer: a curve is
        // resolved against ONE wallpaper, and everything downstream of that
        // choice - which shader program, how many bars, how big a surface -
        // is fixed at startup. Rebuilding all of it in place would be a second
        // implementation of startup; re-exec is the one that already works
        if changed.wallpaper {
            let key = curve::current_wallpaper().and_then(|w| curve::content_key(&w));
            // Nothing to do when neither the old wallpaper nor the new one has
            // settings of its own: both draw the defaults, and restarting to
            // keep drawing the same thing is churn seen as a flicker. The new
            // one's file is looked for now, so one written since startup counts
            let wanted = key.as_deref().is_some_and(|k| {
                self.legacy_curves.contains(k) || WallpaperConfig::path(&self.config_dir, k).exists()
            });
            if key != self.curve_key && (self.own_settings || wanted) {
                if debug_enabled() {
                    say!(
                        "wallpaper changed {:?} -> {key:?}, restarting",
                        self.curve_key
                    );
                }
                self.reexec();
            }
            self.curve_key = key;
        }
        if changed.scheme {
            self.reload_colors();
        }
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
            Request::Status => {
                let data = serde_json::json!({
                    "pid": std::process::id(),
                    "version": env!("CARGO_PKG_VERSION"),
                    "exe": std::env::current_exe().ok().map(|p| p.display().to_string()),
                    "config": self.config_path.display().to_string(),
                    "mode": self.mode,
                    "pinned_output": self.pinned_output,
                    "placed_on": self.placed_on,
                    "covered": self.covered,
                    "outputs": self.output_state.outputs().filter_map(|o| self.output_state.info(&o)?.name).collect::<Vec<_>>(),
                    "on_fullscreen": self.on_fullscreen,
                    "output_size": self.placed_size,
                    // Surface pixels per logical one: above 1 only when sharp on a scaled monitor
                    "scale": self.scale,
                    "surface_px": [self.width, self.height],
                    "bars": self.bar_count,
                    "bars_from": self.bars_from,
                    "palette": self.palette_from,
                    "path_palettes": self.palettes.len() - 1,
                    "framerate": self.framerate,
                    "framerate_from": self.framerate_from,
                    "parked": self.idle,
                    "asleep": self.audio.asleep(),
                    "capturing": self.audio.capturing(),
                    "presenter": if self.link.is_some() { "hyprland plugin" } else { "surface" },
                    "monitor_dark": self.monitor_dark,
                    "plugin": self.plugin_presence.describe(self.plugin_socket.as_deref()),
                    "plugin_socket": self.plugin_socket,
                    "plugin_file": self.plugin_file(),
                    "disabled": false,
                    "curve_key": self.curve_key,
                });
                control::write_response(stream, &Response::ok(Some(data)));
            }
            // Answer before acting: re-exec never comes back to write one
            Request::Move { output } => {
                control::write_response(stream, &Response::ok(None));
                self.reexec_pinned(output.as_deref().map_or(Pin::Clear, Pin::Set));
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

    /// Start over, because the bar count changed and cannot be changed in place
    ///
    /// It reaches the GPU as an index buffer sized once at startup, and reaches
    /// cava as a config written to that child's stdin at exec time. Neither is
    /// reachable from here, so a fresh process is the only honest way to apply
    /// a new count - which is why colours update live and this does not
    ///
    /// exec, rather than a stop and start. exec keeps the PID, so the service
    /// sees its main process carry on and every guard built on "is one
    /// running" stays true right through the swap - there is never a moment
    /// with zero or two instances. The environment carries over too, so a
    /// CAVAWALL_OUTPUT pin set by `cavawall move` survives the restart
    fn reexec(&mut self) {
        self.reexec_pinned(Pin::Keep);
    }

    /// `reexec`, doing what `pin` says with CAVAWALL_OUTPUT
    fn reexec_pinned(&mut self, pin: Pin) {
        // On exec our Wayland connection closes exactly as it would on a kill
        self.clear_surface();
        reap_children();
        let err = exec_self(pin, &[]);
        // Only reachable if the exec failed. Carrying on at the old bar count
        // beats dying over a settings change: the surface just cleared gets
        // repainted by the next draw, so the visible cost is one blank frame
        //
        // The clear colour has to go back: it is set once at startup now, so
        // the transparent one above would otherwise stand for the session
        unsafe {
            gl::ClearColor(
                self.background_color[0],
                self.background_color[1],
                self.background_color[2],
                self.background_color[3],
            );
        }
        say!("re-exec failed, keeping {} bars: {err}", self.bar_count);
    }

    /// Re-resolve the palettes against the current scheme and re-upload them
    ///
    /// Cheap enough to do inline: one small buffer upload, no pipeline rebuild,
    /// no surface reconfigure. Nothing reachable from here can change a stop
    /// COUNT - a role the scheme lacks falls back to that stop's own hex rather
    /// than dropping it - so every slot stays put, no geometry is invalidated
    /// and the next frame simply draws in the new colours
    ///
    /// A scheme that will not read or parse leaves the current palette alone
    /// instead of falling back to the static one. The file is written while we
    /// may be reading it, and a momentary flash of the fallback palette every
    /// time the wallpaper changes would be worse than a frame of staleness
    fn reload_colors(&mut self) {
        // `cavawall refresh` asks too, and must not switch a static palette to
        // live colours
        if !self.follow_colors {
            return;
        }
        let Some(live) = scheme::colours() else {
            return;
        };
        let rgba: Vec<Vec<[f32; 4]>> = self.palettes.iter().map(|p| resolve_stops(p, Some(&live))).collect();
        debug_palette("reloaded", &rgba[0]);
        // Every bar is repainted in new colours, which bar heights do not
        // describe: without this the next frame would declare only the bars
        // that moved and leave the rest in the old palette on screen
        self.force_full_damage = true;
        let buf = gradient_buffer(&rgba);
        let mean = palette_mean(&rgba[0]);
        unsafe {
            // The matte tone is the palette's mean, so a new palette means a
            // new tone; leaving it would flatten toward the old scheme
            gl::Uniform3f(self.matte_color_location, mean[0], mean[1], mean[2]);
            gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, self.gradient_colors_ssbo);
            gl::BufferData(
                gl::SHADER_STORAGE_BUFFER,
                buf.len() as GLsizeiptr,
                buf.as_ptr().cast::<ffi::c_void>(),
                gl::STATIC_DRAW,
            );
            gl::BindBufferBase(gl::SHADER_STORAGE_BUFFER, 0, self.gradient_colors_ssbo);
            gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, 0);
        }
        self.send_scene();
    }

    /// Hand the plugin what the surface would show, read back from the GL
    /// state the surface draws with. Whenever that state changes
    fn send_scene(&mut self) {
        // Placed in logical pixels; the shaders count in the surface's own
        let (o, logical) = (self.surface_origin, |v: u32| self.logical(v) as i32);
        let region = [logical(o.0), logical(o.1), logical(self.width), logical(self.height)];
        let pixels = [self.width, self.height];
        let (Some(link), Some(sources), Some(monitor)) = (&mut self.link, &self.es_sources, &self.placed_on) else { return };
        let mut scene = plugin::Scene::new(monitor.clone(), (region, pixels), sources.clone(), self.bar_count);
        // SAFETY: a context is current, and the program is the one linked at
        // startup
        unsafe { scene.capture(self.program) };
        if let Err(e) = link.setup(&scene) {
            say!("the setup did not reach the Hyprland plugin ({e})");
            self.plugin_gone();
        }
    }

    /// The plugin's socket has something: word on its monitor, or its going
    fn plugin_heard(&mut self) {
        let Some(link) = &self.link else { return };
        match link.receive() {
            plugin::Heard::Nothing => {}
            plugin::Heard::Monitor(on) => self.monitor_shows(on),
            plugin::Heard::Gone(why) => self.plugin_left(why),
        }
    }

    /// The plugin's monitor went dark or lit again. Nothing it draws shows
    /// while dark, and no frame callback says so, so capture waits here
    fn monitor_shows(&mut self, on: bool) {
        if self.monitor_dark != on {
            return;
        }
        self.monitor_dark = !on;
        if debug_enabled() {
            say!("the plugin's monitor is {}", if on { "on; capture resumed" } else { "off; capture paused" });
        }
        if on && self.audio_paused && self.placed_on.is_some() && !self.stalled {
            self.audio.set_active(true);
            self.audio_paused = false;
            self.clock.restart(Instant::now());
        } else if !on && !self.audio_paused {
            self.audio.set_active(false);
            self.audio_paused = true;
        }
    }

    /// The plugin closed or was unloaded: the surface, built all along and
    /// never shown, takes over
    fn plugin_gone(&mut self) {
        let why = self.link.as_ref().and_then(plugin::Link::reason);
        self.plugin_left(why);
    }

    fn plugin_left(&mut self, why: Option<String>) {
        if let Some(link) = self.link.take() {
            self.poll.remove(link.fd());
        }
        // The surface finds a dark monitor out itself, by its frame callbacks
        if self.monitor_dark {
            self.monitor_shows(true);
        }
        match &why {
            Some(why) => say!("the Hyprland plugin turned the scene down ({why}); drawing on the surface"),
            None => say!("the Hyprland plugin went away; drawing on the surface"),
        }
        self.plugin_presence = why.map_or(plugin::Presence::Closed, plugin::Presence::Declined);
        self.force_full_damage = true;
        self.redraw = true;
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
            if self.stalled && !self.frame_pending {
                self.resume();
            }
            // Configures come in pairs; the scene goes once both are in
            if self.scene_owed {
                self.scene_owed = false;
                self.send_scene();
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
    const fn wants_compositor(&self) -> bool {
        self.audio_paused
            || self.audio.asleep()
            || self.placed_on.is_none()
            || (self.fresh && !self.idle && (!self.redraw || self.frame_pending))
    }

    /// Draw when both halves are in: the compositor wants a frame, and the
    /// analysis has made one. Whichever arrives second draws it
    fn maybe_draw(&mut self) {
        if self.redraw && self.fresh && !self.frame_pending && !self.idle && self.placed_on.is_some() {
            self.draw();
        }
    }

    /// One frame from the audio taken since the last. What the compositor
    /// sent comes first, so a frame callback that arrived since lets this
    /// frame be drawn
    fn make_frame(&mut self, now: Instant, queue: &mut EventQueue<Self>) {
        if let Err(e) = events::sync(queue, self) {
            Self::connection_lost(&e);
        }
        // The last drawn frame's callback is still out a whole frame later
        self.unanswered = if self.frame_pending { self.unanswered + 1 } else { 0 };
        if self.clock.period * self.unanswered > STALL {
            self.stall();
            return;
        }
        self.on_audio_tick();
        self.clock.made(now);
    }

    /// The compositor has shown nothing for `STALL`: the output is off or
    /// locked. Capture and the analysis wait for the callback that is still
    /// out, which comes once it shows the surface again
    fn stall(&mut self) {
        if debug_enabled() {
            say!("no frame callback for {} frames; capture paused", self.unanswered);
        }
        self.audio.set_active(false);
        self.audio_paused = true;
        self.stalled = true;
    }

    fn resume(&mut self) {
        if debug_enabled() {
            say!("frame callback back; capture resumed");
        }
        self.stalled = false;
        self.unanswered = 0;
        if self.audio_paused && self.placed_on.is_some() {
            self.audio.set_active(true);
            self.audio_paused = false;
            self.clock.restart(Instant::now());
        }
    }

    /// One frame of analysis, unless the sleep timer has it asleep
    fn on_audio_tick(&mut self) {
        if self.audio_paused {
            return;
        }
        match self.audio.tick(&mut self.cava_buffer) {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => self.clear_and_exit_with(&e, 1),
        }
        let loud = !is_silent(&self.cava_buffer);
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

    /// A new frame is in `cava_buffer`; `loud` says whether it is over the
    /// silence threshold
    fn frames_arrived(&mut self, loud: bool) {
        self.fresh = true;
        if self.idle {
            if !loud {
                return;
            }
            self.idle = false;
            // Parked frames were never presented, so prev_frame describes one
            // older than what is on screen
            self.force_full_damage = true;
            self.redraw = true;
        } else if self.silent_frames > SILENT_GRACE_FRAMES && self.prev_frame.iter().any(|&b| b != 0) {
            // Silent is not zero: bars under the threshold are still a few
            // pixels tall, and parking froze them on screen as a line. Present
            // one flat frame first and park on the next silent one; zero height
            // is a degenerate quad in every mode, so nothing is left behind
            self.cava_buffer.fill(0);
        } else if self.silent_frames > SILENT_GRACE_FRAMES {
            // PARK: no draw and no commit. Hyprland damages a layer by its
            // geometry on any commit, buffer attached or not, so even a
            // bufferless one recomposites the band. The grace lets the bars
            // finish falling first: with monstercat=1.5 and noise_reduction=60
            // a tone cut from full volume decays below the threshold in 8
            // frames (0.18s); the rest of the 23 (0.51s) is hysteresis, so a
            // gap between tracks does not park and unpark repeatedly
            if debug_enabled() {
                say!("parking (silent_frames={})", self.silent_frames);
            }
            self.idle = true;
            return;
        }
        self.maybe_draw();
    }

    /// Leave the way SIGTERM does. `panic = "abort"` skips all cleanup, so
    /// panicking instead leaves the last frame burnt onto the wallpaper
    ///
    /// Rank a connected output; lower wins, None means "not eligible at all".
    ///
    /// A pin excludes everything else outright rather than merely preferring
    /// the pinned output - when `cavawall move eDP-1` names a monitor, falling
    /// back to another would defeat the point
    fn output_rank(&self, name: &str) -> Option<u8> {
        if self.on_fullscreen == FullscreenPolicy::Move && self.covered.contains(name) {
            return None;
        }
        match &self.pinned_output {
            Some(pin) => (pin == name).then_some(0),
            None => Some(u8::from(is_builtin_connector(name))),
        }
    }

    /// The output we should be on, out of everything currently connected
    ///
    /// Ties break on name purely so the choice is stable: two externals must
    /// not swap between calls and rebuild the surface each time
    ///
    /// Hands back the name it resolved, so the caller does not clone it again
    fn choose_output(&self) -> Option<(wl_output::WlOutput, OutputInfo, String)> {
        self.output_state
            .outputs()
            .filter_map(|o| {
                let info = self.output_state.info(&o)?;
                // No logical size yet means the compositor has not finished
                // describing it; set_size would have nothing to work from
                info.logical_size?;
                let name = info.name.clone()?;
                let rank = self.output_rank(&name)?;
                Some((rank, name, o, info))
            })
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
            .map(|(_, name, o, info)| (o, info, name))
    }

    /// Re-run the whole output policy against what is connected right now, and
    /// move if the answer changed. Every OutputHandler callback funnels here,
    /// so the three cannot drift apart
    fn retarget(&mut self, qh: &QueueHandle<Self>) {
        // Drop a placement whose output is gone before choosing a new one.
        // Checked against the live output list rather than trusting which
        // output the callback named, so this holds no matter what order
        // OutputState applies the removal in
        //
        // Borrowed, not cloned: `placed_on` and `output_state` are separate
        // fields, so both shared borrows coexist
        let still_connected = self.placed_on.as_deref().is_none_or(|current| {
            self.output_state
                .outputs()
                .filter_map(|o| self.output_state.info(&o))
                .any(|i| i.name.as_deref() == Some(current))
        });
        if !still_connected {
            self.placed_on = None;
            self.placed_size = None;
        }

        let chosen = self
            .choose_output()
            .filter(|(_, _, name)| !(self.on_fullscreen == FullscreenPolicy::Pause && self.covered.contains(name)));
        let Some((output, info, name)) = chosen else {
            if self.placed_on.is_some() {
                say!("nothing to show on: {}", if self.covered.is_empty() { "no usable output" } else { "covered by fullscreen" });
            }
            self.hide();
            return;
        };
        if self.placed_on.as_deref() == Some(name.as_str())
            && self.placed_size == info.logical_size
            && (self.sharp_scale(&info) - self.scale).abs() < f64::EPSILON
        {
            return; // already there, same size - nothing worth rebuilding for
        }
        self.place_on(qh, &output, &info, name);
    }

    /// The path's bounding box in output pixels, or None to keep the whole
    /// output
    ///
    /// Bars are angled, so the box is the hull of every bar at full volume,
    /// not just of the path. A box that saves little is not worth the mapping:
    /// below a fifth saved this returns None and the surface stays whole
    fn curve_bbox(&self) -> Option<(u32, u32, u32, u32)> {
        if self.curve_bars.is_empty() {
            return None;
        }
        let (ow, oh) = (self.width as f32, self.height as f32);
        let (x0, y0, x1, y1) = curve::bounds(&self.curve_bars, ow / oh.max(1.0), self.bars_at.mirror);
        // NDC -> pixels, y flipped: NDC counts up, a margin counts down
        let (pad, hw, hh) = (2.0, ow * 0.5, oh * 0.5);
        let left = fma(x0, hw, hw - pad).floor().clamp(0.0, ow);
        let right = fma(x1, hw, hw + pad).ceil().clamp(0.0, ow);
        let top = fma(y1, -hh, hh - pad).floor().clamp(0.0, oh);
        let bottom = fma(y0, -hh, hh + pad).ceil().clamp(0.0, oh);
        // The occluder cuts the box too: every fragment below the ridge is
        // discarded, so the surface never has to reach down there. On a
        // ridgeline that sits high in the frame this is the difference
        // between a band and a strip
        let bottom = self
            .horizon_floor(left / ow, right / ow)
            .map_or(bottom, |h| bottom.min(fma(h, -oh, oh + pad).ceil().clamp(0.0, oh)));
        let (w, h) = ((right - left).max(1.0), (bottom - top).max(1.0));
        if w * h > ow * oh * 0.8 {
            return None;
        }
        Some((left as u32, top as u32, w as u32, h as u32))
    }

    /// How this wallpaper's coordinates land on an output of this size
    ///
    /// Without a readable image size there is nothing to crop against, so the
    /// image is taken as already output-shaped
    fn fit_for(&self, out: (u32, u32)) -> curve::Fit {
        match (self.curve_fit, self.curve_image) {
            (FitMode::Cover, Some(image)) => curve::Fit::cover(image, out),
            _ => curve::Fit::STRETCH,
        }
    }

    /// The lowest any silhouette drops across `x0..x1`, as a height above the
    /// bottom of the output, or None when none of them do
    ///
    /// Below this nothing is drawn at any x in the range, so it is a floor
    /// for the surface and not just for one column
    fn horizon_floor(&self, x0: f32, x1: f32) -> Option<f32> {
        let n = self.curve_horizon.len();
        if n < 2 {
            return None;
        }
        let last = n - 1;
        let lo = (x0.clamp(0.0, 1.0) * last as f32).floor() as usize;
        let hi = (x1.clamp(0.0, 1.0) * last as f32).ceil() as usize;
        self.curve_horizon[lo.min(last)..=hi.min(last)]
            .iter()
            .copied()
            .reduce(f32::min)
    }

    /// Nothing can be shown: unmap the surface and stop capture, so a covered
    /// or outputless instance costs nothing until it can draw again
    fn hide(&mut self) {
        if let Some(link) = &self.link {
            link.hide();
        }
        if self.placed_on.take().is_some() {
            self.surface.attach(None, 0, 0);
            self.surface.commit();
        }
        self.placed_size = None;
        if !self.audio_paused {
            self.audio.set_active(false);
            self.audio_paused = true;
        }
    }

    /// A window's fullscreen state or outputs changed, from foreign-toplevel
    pub fn recheck_toplevels(&mut self, qh: &QueueHandle<Self>) {
        let now = self.toplevels.covered(|o| self.output_state.info(o)?.name);
        if now != self.covered {
            self.covered = now;
            self.retarget(qh);
        }
    }

    /// Hyprland said something that may cover or uncover a monitor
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

    /// Surface pixels per logical one on `info`: the monitor's own when it is
    /// scaled up and `sharp` is on, else 1 and the compositor scales the surface
    fn sharp_scale(&self, info: &OutputInfo) -> f64 {
        let (Some((logical, _)), Some(mode)) = (info.logical_size, info.modes.iter().find(|m| m.current)) else { return 1.0 };
        let scale = output_scale(mode.dimensions, logical, info.transform);
        if self.sharp && self.viewporter.is_some() && scale > 1.0 { scale } else { 1.0 }
    }

    /// Logical pixels in the surface's own
    fn px(&self, v: u32) -> u32 {
        to_px(v, self.scale)
    }

    /// The surface's own pixels in logical ones
    fn logical(&self, v: u32) -> u32 {
        to_logical(v, self.scale)
    }

    /// Build a fresh layer surface on `output` and start drawing to it
    ///
    /// Moving is always a rebuild: a layer surface belongs to the output it was
    /// created for and there is no request to move one across
    fn place_on(
        &mut self,
        qh: &QueueHandle<Self>,
        output: &wl_output::WlOutput,
        info: &OutputInfo,
        name: String,
    ) {
        let Some(logical_size) = info.logical_size else {
            return;
        };
        self.scale = self.sharp_scale(info);
        if debug_enabled() {
            say!("placing on {name} ({}x{}, drawn at scale {:.3})", logical_size.0, logical_size.1, self.scale);
        }
        if self.audio_paused {
            self.audio.set_active(true);
            self.audio_paused = false;
            self.clock.restart(Instant::now());
        }
        self.surface = self.compositor.create_surface(qh);
        let fresh = self.layer_shell.create_layer_surface(
            qh,
            self.surface.clone(),
            Layer::Bottom,
            Some("cavawall"),
            Some(output),
        );
        // Kept alive until EGL has moved off it: dropping a LayerSurface
        // destroys its wl_surface too, and the EGL window still points there
        let old_layer = std::mem::replace(&mut self.layer_surface, fresh);
        // Sharp, the buffer is the monitor's own pixels and this lays it over
        // the logical size the compositor places the surface at
        let old_viewport = self.viewport.take();
        if self.scale > 1.0 {
            self.viewport = self.viewporter.as_ref().map(|v| v.get_viewport(&self.surface, qh, wayland::ViewData));
        }
        // Placed in logical pixels, as the compositor takes them; the
        // surface's own follow at the end
        self.width = logical_size.0 as u32;
        self.height = logical_size.1 as u32;
        // same empty input region as at startup - the surface is
        // recreated here, so it would otherwise regain the default one
        let input_region = Region::new(&self.compositor).ok();
        if let Some(r) = &input_region {
            self.layer_surface.set_input_region(Some(r.wl_region()));
        }
        // Only ask for the band the bars can actually reach, anchored to the
        // bottom they grow from
        //
        // Hyprland damages a layer by its GEOMETRY, not by the buffer damage
        // a client declares - verified by trying the latter first:
        // eglSwapBuffersWithDamageKHR sent .damage_buffer(0, 377, 1920, 703)
        // 331 times and the damage overlay still showed the whole output.
        // Shrinking the surface moved it immediately. So surface size is the
        // only lever a client has here
        //
        // max_height caps how far up a full-volume bar goes, as a fraction of
        // the screen, so anything above it is cleared-transparent every frame
        // and recomposited for nothing. With the default 0.65 that is the top
        // 35% of the output
        //
        // The bar NDC is rescaled to match (see draw) so the bars look
        // identical - inside a surface that IS the band, they use its full
        // height rather than max_height of it
        self.layer_surface.set_exclusive_zone(-1); // see note at startup
        let requested = match self.mode {
            Mode::Bars => {
                let band = bar_band(&self.bars_at, self.width, self.height);
                self.surface_origin = (band.left, band.top);
                self.layer_surface.set_size(band.width, band.height);
                if band.bottom_row {
                    self.layer_surface.set_anchor(Anchor::BOTTOM);
                } else {
                    self.layer_surface.set_anchor(Anchor::TOP | Anchor::LEFT);
                    self.layer_surface.set_margin(band.top as i32, 0, 0, band.left as i32);
                }
                (band.width, band.height)
            }
            // A square surface keeps NDC square and the circle round with no
            // aspect uniform. Anchored to a corner and positioned
            // with margins rather than left to centre itself, so offset_x/y
            // have somewhere to apply
            //
            // This claims diameter^2 where the bar band claims the full width
            // times max_height - on a 1920x1080 output a 520px circle is 270k
            // pixels against 1.3M, so the same damage argument that shrank the
            // band favours this even more strongly.
            // The path is authored against the OUTPUT, so the surface can be
            // anything as long as the shader maps output NDC into it - which
            // PathScale/PathOffset do. A ridgeline across the upper third of a
            // 1920x1080 output claims about 300k pixels where the whole output
            // is 2.1M, and Hyprland recomposites by geometry
            Mode::Curve => {
                self.curve_output = (self.width, self.height);
                // Both of these depend on the output's shape, because the
                // crop does: a move to a differently proportioned monitor
                // re-lands the whole curve rather than leaving it beside the
                // ridge it was drawn on
                let fit = self.fit_for(self.curve_output);
                let aspect = self.width as f32 / self.height.max(1) as f32;
                curve::build_into(&mut self.curve_bars, &self.curve_paths, self.bar_count, aspect, fit);
                curve::occluder_floor_into(
                    &mut self.curve_horizon,
                    &mut self.horizon_scratch,
                    &self.occluders,
                    self.common_mask,
                    fit,
                );
                self.curve_box = self.curve_bbox();
                if let Some((left, top, w, h)) = self.curve_box {
                    self.surface_origin = (left, top);
                    self.layer_surface.set_size(w, h);
                    self.layer_surface.set_anchor(Anchor::TOP | Anchor::LEFT);
                    self.layer_surface.set_margin(top as i32, 0, 0, left as i32);
                    (w, h)
                } else {
                    self.surface_origin = (0, 0);
                    self.layer_surface.set_size(self.width, self.height);
                    self.layer_surface.set_anchor(Anchor::TOP | Anchor::LEFT);
                    (self.width, self.height)
                }
            }
            Mode::Circle => {
                let d = self.circle.diameter.min(self.width).min(self.height).max(1);
                let (top, left) = self.circle.margins_for(d, self.width, self.height);
                self.surface_origin = (left.max(0) as u32, top.max(0) as u32);
                self.layer_surface.set_size(d, d);
                self.layer_surface.set_anchor(Anchor::TOP | Anchor::LEFT);
                self.layer_surface.set_margin(top, 0, 0, left);
                (d, d)
            }
        };
        self.surface.commit();
        drop(input_region);
        // From here on in the surface's own pixels: what is drawn, the
        // shaders' uniforms and the curve's mapping
        let requested = (self.px(requested.0), self.px(requested.1));
        (self.width, self.height) = requested;
        self.surface_origin = (self.px(self.surface_origin.0), self.px(self.surface_origin.1));
        if self.mode == Mode::Curve {
            self.curve_output = (self.px(self.curve_output.0), self.px(self.curve_output.1));
            self.curve_box = self.curve_box.map(|(left, top, w, h)| (self.px(left), self.px(top), self.px(w), self.px(h)));
        }
        self.rebind_egl(requested);
        if let Some(view) = old_viewport {
            view.destroy();
        }
        // Role object first, then its wl_surface; SCTK's drop does both
        drop(old_layer);
        // A fresh surface carries no frame callback and nothing parked. The
        // configure this commit provokes is what starts the loop, and it only
        // draws because placed_on is set here first. Asleep, the analysis
        // makes no frame to park on until sound comes, so it stays parked
        self.idle = self.audio.asleep();
        self.silent_frames = 0;
        self.frame_pending = false;
        self.redraw = false;
        self.placed_on = Some(name);
        self.placed_size = info.logical_size;
    }

    /// Point EGL at `self.surface`, which has just been replaced
    ///
    /// The context is unbound first: NVIDIA leaves a surface destroyed while
    /// current in a state where the next one fails eglSwapBuffers with
    /// EGL_BAD_SURFACE. The swap interval belongs to the surface, so a new one
    /// is back at the driver's default of 1 - on NVIDIA that is FIFO, which
    /// costs a second commit per frame and a vsync wait inside every swap
    fn rebind_egl(&mut self, (w, h): (u32, u32)) {
        let (w, h) = (w.max(1) as i32, h.max(1) as i32);
        egl.make_current(self.egl_display, None, None, None).ok();
        egl.destroy_surface(self.egl_display, self.egl_surface).ok();
        self.wl_egl_surface =
            WlEglSurface::new(self.surface.id(), w, h).unwrap_or_else(|e| fatal!("cannot create the EGL window for the new surface ({e})"));
        // SAFETY: the window was just created for a live wl_surface and
        // outlives the EGL surface, which is destroyed before it is replaced
        self.egl_surface = unsafe {
            egl.create_window_surface(
                self.egl_display,
                self.egl_config,
                self.wl_egl_surface.ptr() as egl::NativeWindowType,
                None,
            )
        }
        .unwrap_or_else(|e| fatal!("cannot create the EGL surface for the new output ({e})"));
        egl.make_current(
            self.egl_display,
            Some(self.egl_surface),
            Some(self.egl_surface),
            Some(self.egl_context),
        )
        .unwrap_or_else(|e| fatal!("cannot make the new surface current ({e})"));
        if egl.swap_interval(self.egl_display, 0).is_err() && debug_enabled() {
            say!("swap interval unchanged, frames pace on vsync too");
        }
    }

}

/// Upload every bar: one vec4 of base and unit normal, one vec4 of width,
/// reach and occluder mask, and with paths of their own palettes, one vec4
/// saying which palette and where along it
///
/// Rewritten whole, since it changes only when the output's shape does, which
/// is a monitor change, not a frame
///
/// # Safety
/// A GL context must be current and every buffer named must already exist;
/// `palette_ssbo` is 0 when no path has a palette of its own
unsafe fn upload_bars(bars: &[curve::Bar], path_ssbo: u32, width_ssbo: u32, (palette_ssbo, slots): (u32, &[PaletteSlot])) {
    let packed: Vec<[f32; 4]> =
        bars.iter().map(|b| [b.pos[0], b.pos[1], b.normal[0], b.normal[1]]).collect();
    let geom: Vec<[f32; 4]> =
        bars.iter().map(|b| [b.width, b.reach, f32::from(b.mask), 0.0]).collect();
    let palettes = if palette_ssbo == 0 { Vec::new() } else { curve::bar_palettes(bars, slots) };
    // SAFETY: the caller guarantees a current context and live buffers; each
    // is only ever rewritten here, bound to its own binding point
    unsafe {
        let buffers: [(u32, usize, *const ffi::c_void, u32); 3] = [
            (path_ssbo, size_of_val(packed.as_slice()), packed.as_ptr().cast(), 1),
            (width_ssbo, size_of_val(geom.as_slice()), geom.as_ptr().cast(), 3),
            (palette_ssbo, size_of_val(palettes.as_slice()), palettes.as_ptr().cast(), 4),
        ];
        for (buf, bytes, ptr, binding) in buffers.into_iter().filter(|b| b.0 != 0) {
            gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, buf);
            gl::BufferData(gl::SHADER_STORAGE_BUFFER, bytes as GLsizeiptr, ptr, gl::STATIC_DRAW);
            gl::BindBufferBase(gl::SHADER_STORAGE_BUFFER, binding, buf);
        }
        gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, 0);
    }
}

/// Slots in the height ring. A slot is rewritten two frames after the GPU last
/// read it: only one frame callback is ever in flight, and a callback arrives
/// once the compositor has presented - so after the GPU finished - that frame
const RING_SLOTS: u32 = 3;

/// The per-bar heights in a persistently mapped, coherent buffer: a frame
/// costs a memcpy of cava's bytes, and no driver call allocates, orphans or
/// copies anything
struct HeightRing {
    /// Mapped for the life of the process; write-only, never read back
    ptr: std::ptr::NonNull<u8>,
    frame: usize,
    next: u32,
}

impl HeightRing {
    /// Give the bound ARRAY_BUFFER immutable storage for every slot and map
    /// it. None if the driver refuses the mapping
    ///
    /// # Safety
    /// A GL 4.4 context must be current, with the target buffer bound to
    /// ARRAY_BUFFER and no storage yet
    unsafe fn map(frame_bytes: GLsizeiptr) -> Option<Self> {
        let flags = gl::MAP_WRITE_BIT | gl::MAP_PERSISTENT_BIT | gl::MAP_COHERENT_BIT;
        let size = frame_bytes * RING_SLOTS as GLsizeiptr;
        // SAFETY: the caller guarantees the context and the binding
        let ptr = unsafe {
            gl::BufferStorage(gl::ARRAY_BUFFER, size, std::ptr::null(), flags);
            gl::MapBufferRange(gl::ARRAY_BUFFER, 0, size, flags)
        };
        let ptr = std::ptr::NonNull::new(ptr.cast::<u8>())?;
        Some(Self { ptr, frame: usize::try_from(frame_bytes).ok()?, next: 0 })
    }

    /// Copy one frame into the next slot; returns the base instance that
    /// reads it
    fn write(&mut self, frame: &[u8]) -> u32 {
        let slot = self.next;
        self.next = (slot + 1) % RING_SLOTS;
        debug_assert_eq!(frame.len(), self.frame);
        // SAFETY: the mapping is persistent and covers RING_SLOTS frames, so
        // slot * frame + frame is in bounds; coherent, so no flush is needed
        unsafe {
            std::ptr::copy_nonoverlapping(
                frame.as_ptr(),
                self.ptr.as_ptr().add(slot as usize * self.frame),
                self.frame,
            );
        }
        // Heights are two bytes per bar, one per instance
        slot * (self.frame / 2) as u32
    }
}

/// Rasterises every occluder into one integer texture, a bit per occluder,
/// which the curve fragment stage reads to discard what is hidden
///
/// Once per configure rather than once per frame: the shapes only move when
/// the output does, so a frame costs one texel fetch per fragment and no draws
struct MaskPass {
    program: u32,
    scale_location: gl::types::GLint,
    offset_location: gl::types::GLint,
    vao: u32,
    vbo: u32,
    fbo: u32,
    /// R16UI, surface-sized, bound to texture unit 0 for the life of the process
    texture: u32,
}

impl MaskPass {
    /// # Safety
    /// A GL context must be current
    unsafe fn new(texture: u32) -> Self {
        let program = link_program(MASK_VERTEX_SHADER_SRC, MASK_FRAGMENT_SHADER_SRC);
        let (mut vao, mut vbo, mut fbo) = (0, 0, 0);
        // SAFETY: the caller guarantees a current context
        unsafe {
            gl::GenVertexArrays(1, &raw mut vao);
            gl::GenBuffers(1, &raw mut vbo);
            gl::GenFramebuffers(1, &raw mut fbo);
            gl::BindVertexArray(vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, vbo);
            let stride = std::mem::size_of::<curve::MaskVertex>() as GLsizei;
            gl::EnableVertexAttribArray(0);
            gl::VertexAttribPointer(0, 2, gl::FLOAT, gl::FALSE, stride, std::ptr::null());
            gl::EnableVertexAttribArray(1);
            // I, not the float form: the bit has to arrive as an integer
            gl::VertexAttribIPointer(1, 1, gl::UNSIGNED_INT, stride, std::ptr::without_provenance(std::mem::offset_of!(curve::MaskVertex, bit)));
            Self {
                program,
                scale_location: gl::GetUniformLocation(program, c"PathScale".as_ptr()),
                offset_location: gl::GetUniformLocation(program, c"PathOffset".as_ptr()),
                vao,
                vbo,
                fbo,
                texture,
            }
        }
    }

    /// Size the mask to the surface and fill it. Leaves the bar program, VAO
    /// and the default framebuffer bound, as every frame expects
    ///
    /// # Safety
    /// A GL context must be current, and `bar_program`/`bar_vao` must be live
    unsafe fn rasterise(
        &self,
        tris: &[curve::MaskVertex],
        (w, h): (u32, u32),
        (scale, offset): ([f32; 2], [f32; 2]),
        (bar_program, bar_vao): (u32, u32),
    ) {
        let (w, h) = (w.max(1) as GLsizei, h.max(1) as GLsizei);
        // SAFETY: the caller guarantees a current context and live names; the
        // texture is attached to this FBO and nothing samples it until after
        unsafe {
            gl::BindTexture(gl::TEXTURE_2D, self.texture);
            gl::TexImage2D(
                gl::TEXTURE_2D,
                0,
                gl::R16UI as i32,
                w,
                h,
                0,
                gl::RED_INTEGER,
                gl::UNSIGNED_SHORT,
                std::ptr::null(),
            );
            gl::BindFramebuffer(gl::FRAMEBUFFER, self.fbo);
            gl::FramebufferTexture2D(
                gl::FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                self.texture,
                0,
            );
            if debug_enabled() {
                let status = gl::CheckFramebufferStatus(gl::FRAMEBUFFER);
                if status != gl::FRAMEBUFFER_COMPLETE {
                    say!("occluder mask framebuffer incomplete: {status:#x}");
                }
            }
            gl::Viewport(0, 0, w, h);
            gl::ClearBufferuiv(gl::COLOR, 0, [0u32; 4].as_ptr());
            gl::BindBuffer(gl::ARRAY_BUFFER, self.vbo);
            gl::BufferData(
                gl::ARRAY_BUFFER,
                std::mem::size_of_val(tris) as GLsizeiptr,
                tris.as_ptr().cast(),
                gl::STATIC_DRAW,
            );
            gl::UseProgram(self.program);
            gl::Uniform2f(self.scale_location, scale[0], scale[1]);
            gl::Uniform2f(self.offset_location, offset[0], offset[1]);
            gl::BindVertexArray(self.vao);
            // XOR per bit is a parity fill; logic op replaces blending here
            gl::Enable(gl::COLOR_LOGIC_OP);
            gl::LogicOp(gl::XOR);
            gl::DrawArrays(gl::TRIANGLES, 0, tris.len() as GLsizei);
            gl::Disable(gl::COLOR_LOGIC_OP);
            if debug_enabled() {
                let err = gl::GetError();
                say!(
                    "occluder mask {w}x{h}, {} triangles, GL error {err:#x}",
                    tris.len() / 3
                );
            }
            gl::BindFramebuffer(gl::FRAMEBUFFER, 0);
            gl::UseProgram(bar_program);
            gl::BindVertexArray(bar_vao);
        }
    }
}

impl AppState {
    /// Present the frame, telling the compositor only what changed
    fn present(&mut self) {
        let mut rects = [0 as egl::Int; DAMAGE_BUCKETS * 4];
        let len = match self.swap_damage {
            // DamageMap buckets a bar by its x column, which only means
            // anything when bars are a row. A circle's bar sweeps an arc whose
            // bounding box depends on its angle, and the surface is already
            // diameter^2 rather than a full-width band - so declare all of it
            // and keep the per-bar arithmetic out of the frame entirely
            Some(_) if !self.force_full_damage && self.mode == Mode::Bars => {
                damage_rects(&self.cava_buffer, &self.prev_frame, &self.damage_map, &mut rects)
            }
            // Whole surface. EGL reads zero rects the same way, so an empty
            // list can never say "nothing changed" - draw() skips that frame
            _ => {
                rects[..4].copy_from_slice(&[0, 0, self.width as i32, self.height as i32]);
                4
            }
        };
        self.force_full_damage = false;
        // Swapped, not copied: the next read fills a whole frame, so the
        // buffer that just became stale is exactly the one to read into.
        // Two pointers instead of a memcpy
        std::mem::swap(&mut self.cava_buffer, &mut self.prev_frame);

        match self.swap_damage {
            // SAFETY: display and surface are current and live, and `rects`
            // holds `len` valid ints, which is `len / 4` complete rectangles
            Some(f) => {
                let ok = unsafe {
                    f(
                        self.egl_display.as_ptr(),
                        self.egl_surface.as_ptr(),
                        rects.as_ptr(),
                        (len / 4) as egl::Int,
                    )
                };
                if ok == egl::FALSE {
                    fatal!("presenting a frame failed; the GL context was probably lost, restart with `cavawall start`");
                }
            }
            None => {
                // A lost context - a GPU reset, a resume - is the realistic cause
                if let Err(e) = egl.swap_buffers(self.egl_display, self.egl_surface) {
                    fatal!("presenting a frame failed ({e}); the GL context was probably lost, restart with `cavawall start`");
                }
            }
        }
    }

    /// Render the newest cava frame. Only ever called from `maybe_draw`
    pub fn draw(&mut self) {
        self.redraw = false;
        self.fresh = false;
        // Heights that move no edge a pixel draw the same picture, so there
        // is nothing to present. No commit is the saving; with no callback
        // coming, the next tick reads the next frame
        if !self.force_full_damage && !moved_visibly(&self.cava_buffer, &self.prev_frame, self.pixel_step) {
            self.redraw = true;
            return;
        }
        // The compositor draws: hand over the heights, and the next frame is
        // owed at once, with no callback to wait for
        if let Some(link) = &mut self.link {
            link.frame(&self.cava_buffer);
            std::mem::swap(&mut self.cava_buffer, &mut self.prev_frame);
            self.force_full_damage = false;
            self.redraw = true;
            return;
        }

        // One float per bar, and that is the whole per-frame vertex payload.
        // NDC: -1.0 bottom, +1.0 top. max_height is NOT applied here - the
        // surface is already sized to that fraction of the screen, so a
        // full-volume bar fills it exactly. Applying it twice made the bars
        // max_height^2 tall, visibly short
        unsafe {
            let base = if let Some(ring) = &mut self.ring {
                ring.write(&self.cava_buffer)
            } else {
                // Respecifying the store orphans it, so the driver never
                // waits for the GPU to finish reading the old one
                gl::BindBuffer(gl::ARRAY_BUFFER, self.height_vbo);
                gl::BufferData(
                    gl::ARRAY_BUFFER,
                    self.frame_bytes,
                    self.cava_buffer.as_ptr().cast(),
                    gl::DYNAMIC_DRAW,
                );
                0
            };
            gl::Clear(gl::COLOR_BUFFER_BIT);
            // Every bar of every mode in one draw: four vertices per instance,
            // each its own strip, so there is nothing to index. Occluders cut
            // curve bars in the fragment stage against a mask rasterised once
            // per configure, so no path needs a draw of its own. The base
            // instance picks the ring slot; gl_InstanceID still starts at 0
            gl::DrawArraysInstancedBaseInstance(
                gl::TRIANGLE_STRIP,
                0,
                4,
                self.bar_count as GLsizei,
                base,
            );
        }
        // Ask for the next callback BEFORE the swap, never after. The request
        // is double-buffered state and takes effect on the next commit, which
        // the swap provides; requested afterwards it waits for a commit that
        // may never come. frame-then-swap keeps exactly one callback in flight
        self.surface.frame(&self.qh, FrameCallbackData(self.surface.clone()));
        self.frame_pending = true;
        self.present();
    }
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
