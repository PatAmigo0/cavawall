//! The GL context cavawall draws its own surfaces with. Never made while the
//! Hyprland plugin draws, so that path loads no GPU driver at all

use crate::*;

/// One EGL context and the surface current on it
pub struct Gpu {
    pub display: egl::Display,
    pub config: egl::Config,
    pub context: egl::Context,
    /// None when the driver lacks swap-with-damage; every frame then
    /// declares the whole surface
    pub swap_damage: Option<SwapDamageFn>,
    /// Immutable buffer storage is there, so heights go through a mapping
    pub persistent: bool,
    /// The unit quad every bar is an instance of, shared by every view
    pub quad_vbo: u32,
    /// The view whose surface is current; None is the bootstrap surface
    pub current: Option<u32>,
    /// The view whose program, buffers and uniforms are bound. Anything else
    /// that binds GL state clears it
    pub bound: Option<u32>,
    /// Where the context rests while no view's surface is current
    rest: Rest,
}

/// The context's place between views: on no surface at all, where EGL allows
/// it, else on one made for the purpose and never shown
enum Rest {
    Surfaceless,
    Bootstrap {
        surface: egl::Surface,
        /// What the EGL surface draws on, held for as long as it lives
        _owners: (WlSurface, LayerSurface, WlEglSurface),
    },
}

impl Gpu {
    /// A desktop GL 4.3 context, current on no surface where EGL allows it,
    /// with the state every draw shares set once
    pub fn new(conn: &Connection, shell: (&CompositorState, &LayerShell), qh: &QueueHandle<AppState>, background: [f32; 4]) -> Self {
        egl.bind_api(egl::OPENGL_API).unwrap_or_else(|e| fatal!("EGL has no desktop OpenGL API ({e}); is the GPU driver's EGL installed?"));
        // SAFETY: the display pointer is the live Wayland connection's
        let display = unsafe { egl.get_display(conn.display().id().as_ptr().cast::<std::ffi::c_void>()) }
            .unwrap_or_else(|| fatal!("EGL has no display for this Wayland connection"));
        egl.initialize(display).unwrap_or_else(|e| fatal!("EGL will not initialise ({e})"));
        // Colour only: occluders live in a texture, so there is no stencil or
        // depth buffer to allocate, clear or scan out beside every frame
        const ATTRIBUTES: [i32; 9] = [egl::RED_SIZE, 8, egl::GREEN_SIZE, 8, egl::BLUE_SIZE, 8, egl::ALPHA_SIZE, 8, egl::NONE];
        let config = egl
            .choose_first_config(display, &ATTRIBUTES)
            .ok()
            .flatten()
            .unwrap_or_else(|| fatal!("EGL offers no 8-bit RGBA config"));
        // 4.3 is the floor: the shaders are `#version 430 core` and index SSBOs
        const fn context_attributes(minor: i32) -> [i32; 7] {
            [egl::CONTEXT_MAJOR_VERSION, 4, egl::CONTEXT_MINOR_VERSION, minor, egl::CONTEXT_OPENGL_PROFILE_MASK, egl::CONTEXT_OPENGL_CORE_PROFILE_BIT, egl::NONE]
        }
        let context = [6, 5, 4, 3]
            .into_iter()
            .find_map(|minor| egl.create_context(display, config, None, &context_attributes(minor)).ok())
            .unwrap_or_else(|| fatal!("the GPU driver gives no OpenGL 4.3 core context, which cavawall needs"));
        // EGL 1.5 has surfaceless contexts, as the extension did before it
        let surfaceless = egl.query_string(Some(display), egl::EXTENSIONS).is_ok_and(|e| e.to_string_lossy().contains("EGL_KHR_surfaceless_context"))
            || egl.query_string(Some(display), egl::VERSION).is_ok_and(|v| at_least(&v.to_string_lossy(), (1, 5)));
        let rest = if surfaceless && egl.make_current(display, None, None, Some(context)).is_ok() {
            Rest::Surfaceless
        } else {
            let rest = Rest::bootstrap(display, config, shell, qh);
            if let Rest::Bootstrap { surface, .. } = &rest {
                egl.make_current(display, Some(*surface), Some(*surface), Some(context)).unwrap_or_else(|e| fatal!("cannot make the GL context current ({e})"));
            }
            rest
        };
        // Null for what the driver lacks: gl asks for every function it knows
        gl::load_with(|name| egl.get_proc_address(name).map_or(std::ptr::null(), |f| f as *const std::ffi::c_void));
        // SAFETY: a context is current; glGetString points into the driver's
        // own static table, so it is borrowed, never freed
        let version = unsafe {
            let data = gl::GetString(gl::VERSION);
            if data.is_null() { std::borrow::Cow::Borrowed("unknown") } else { CStr::from_ptr(data.cast()).to_string_lossy() }
        };
        say!("OpenGL {version}");
        // Immutable buffer storage, and so a persistent mapping, is core from 4.4
        // SAFETY: a context is current
        let persistent = unsafe {
            let (mut major, mut minor) = (0, 0);
            gl::GetIntegerv(gl::MAJOR_VERSION, &raw mut major);
            gl::GetIntegerv(gl::MINOR_VERSION, &raw mut minor);
            let ok = major > 4 || (major == 4 && minor >= 4);
            if debug_enabled() {
                say!("GL {major}.{minor}, persistent height ring {}", if ok { "on" } else { "off" });
            }
            ok
        };
        say!("EGL {}", egl.version());
        let swap_damage = load_swap_with_damage(display);
        if debug_enabled() {
            say!("swap-with-damage {}", if swap_damage.is_some() { "available" } else { "MISSING - every frame will declare the whole surface" });
        }
        let mut quad_vbo = 0;
        // SAFETY: a context is current; the buffer is made here
        unsafe {
            gl::GenBuffers(1, &raw mut quad_vbo);
            gl::BindBuffer(gl::ARRAY_BUFFER, quad_vbo);
            gl::BufferData(gl::ARRAY_BUFFER, std::mem::size_of_val(&UNIT_QUAD) as GLsizeiptr, UNIT_QUAD.as_ptr().cast(), gl::STATIC_DRAW);
            gl::Enable(gl::BLEND);
            // The compositor reads the surface as premultiplied: colour takes
            // the fragment's alpha, and alpha adds up rather than squaring
            gl::BlendFuncSeparate(gl::SRC_ALPHA, gl::ONE_MINUS_SRC_ALPHA, gl::ONE, gl::ONE_MINUS_SRC_ALPHA);
            gl::ClearColor(background[0], background[1], background[2], background[3]);
        }
        if debug_enabled() {
            say!("GL context {}", if matches!(rest, Rest::Surfaceless) { "on no surface between views" } else { "on a bootstrap surface between views" });
        }
        Self { display, config, context, swap_damage, persistent, quad_vbo, current: None, bound: None, rest }
    }

    /// Frame callbacks pace a layer surface; the default interval of 1 adds
    /// the driver's own vsync wait inside every swap. Set per surface, on the
    /// current one
    fn pace_by_callbacks(&self) {
        if egl.swap_interval(self.display, 0).is_err() && debug_enabled() {
            say!("swap interval unchanged, frames pace on vsync too");
        }
    }

    /// Make view `id`'s surface current, when it is not already
    pub fn make_current(&mut self, id: u32, surface: egl::Surface) {
        if self.current == Some(id) {
            return;
        }
        egl.make_current(self.display, Some(surface), Some(surface), Some(self.context))
            .unwrap_or_else(|e| fatal!("cannot make a monitor's surface current ({e})"));
        self.current = Some(id);
    }

    /// A new view's surface, current from now on and paced by its callbacks
    pub fn adopt(&mut self, id: u32, surface: egl::Surface) {
        self.make_current(id, surface);
        self.pace_by_callbacks();
    }

    /// Off view `id`'s surface, before it goes away
    pub fn leave(&mut self, id: u32) {
        if self.current != Some(id) {
            return;
        }
        let surface = match &self.rest {
            Rest::Surfaceless => None,
            Rest::Bootstrap { surface, .. } => Some(*surface),
        };
        egl.make_current(self.display, surface, surface, Some(self.context)).unwrap_or_else(|e| fatal!("cannot make the GL context current ({e})"));
        self.current = None;
        self.bound = None;
    }

    /// Present view `surface`'s frame, declaring `rects` (x, y, w, h each) or
    /// the whole surface where the driver cannot take damage
    pub fn present(&self, surface: egl::Surface, rects: &[egl::Int]) {
        match self.swap_damage {
            Some(f) => {
                // SAFETY: display and surface are current and live, and `rects`
                // holds whole rectangles of four ints
                let ok = unsafe { f(self.display.as_ptr(), surface.as_ptr(), rects.as_ptr(), (rects.len() / 4) as egl::Int) };
                if ok == egl::FALSE {
                    fatal!("presenting a frame failed; the GL context was probably lost, restart with `cavawall start`");
                }
            }
            // A lost context - a GPU reset, a resume - is the realistic cause
            None => {
                if let Err(e) = egl.swap_buffers(self.display, surface) {
                    fatal!("presenting a frame failed ({e}); the GL context was probably lost, restart with `cavawall start`");
                }
            }
        }
    }
}

impl Rest {
    /// A 256x256 layer surface that is never drawn, so never shown, for the
    /// context to rest on where EGL wants a surface for it
    fn bootstrap(display: egl::Display, config: egl::Config, (compositor, layer_shell): (&CompositorState, &LayerShell), qh: &QueueHandle<AppState>) -> Self {
        let surface = compositor.create_surface(qh);
        let layer = layer_shell.create_layer_surface(qh, surface.clone(), Layer::Bottom, Some("cavawall"), None);
        // Empty input region: a wallpaper must never accept pointer input
        let input_region = Region::new(compositor).ok();
        if let Some(r) = &input_region {
            layer.set_input_region(Some(r.wl_region()));
        }
        layer.set_exclusive_zone(-1);
        layer.set_size(256, 256);
        layer.set_anchor(Anchor::TOP);
        surface.commit();
        drop(input_region);
        let wl_egl = WlEglSurface::new(surface.id(), 256, 256).unwrap_or_else(|e| fatal!("cannot create the EGL window ({e})"));
        // SAFETY: the window was just made for a live wl_surface and lives as
        // long as this value, which owns both
        let egl_surface = unsafe { egl.create_window_surface(display, config, wl_egl.ptr() as egl::NativeWindowType, None) }
            .unwrap_or_else(|e| fatal!("cannot create the EGL surface ({e})"));
        Self::Bootstrap { surface: egl_surface, _owners: (surface, layer, wl_egl) }
    }
}

/// Whether an EGL version string, "1.5 Mesa ..." or the like, is `want` or past
fn at_least(version: &str, want: (u32, u32)) -> bool {
    let mut parts = version.split(|c: char| c == '.' || c.is_whitespace()).map(|p| p.parse::<u32>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= want
}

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

/// One unit quad in triangle-strip order: top-left, top-right, bottom-left,
/// bottom-right. Each instance is its own strip, so bars cannot run into one
/// another and there is nothing to index
pub const UNIT_QUAD: [f32; 8] = [0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0];
