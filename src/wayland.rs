//! Wayland protocol handlers for `AppState`.

use super::*;
use smithay_client_toolkit::dispatch2::Dispatch2;
use wayland_client::WEnum;
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::output_power_management::v1::client::{zwlr_output_power_manager_v1, zwlr_output_power_v1};

/// User data of the viewporter and of each viewport. Neither sends events
#[derive(Default)]
pub struct ViewData;

impl Dispatch2<wp_viewporter::WpViewporter, AppState> for ViewData {
    fn event(&self, _: &mut AppState, _: &wp_viewporter::WpViewporter, _: wp_viewporter::Event, _: &Connection, _: &QueueHandle<AppState>) {}
}

impl Dispatch2<wp_viewport::WpViewport, AppState> for ViewData {
    fn event(&self, _: &mut AppState, _: &wp_viewport::WpViewport, _: wp_viewport::Event, _: &Connection, _: &QueueHandle<AppState>) {}
}

/// User data of the output power manager, which sends no events
#[derive(Default)]
pub struct PowerManagerData;

/// A view's output power object, by the view's id. Only listened to: a
/// monitor going off hides nothing, but nothing drawn there shows
pub struct PowerData(pub u32);

impl Dispatch2<zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1, AppState> for PowerManagerData {
    fn event(&self, _: &mut AppState, _: &zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1, _: zwlr_output_power_manager_v1::Event, _: &Connection, _: &QueueHandle<AppState>) {}
}

impl Dispatch2<zwlr_output_power_v1::ZwlrOutputPowerV1, AppState> for PowerData {
    fn event(&self, state: &mut AppState, power: &zwlr_output_power_v1::ZwlrOutputPowerV1, event: zwlr_output_power_v1::Event, _: &Connection, _: &QueueHandle<AppState>) {
        match event {
            zwlr_output_power_v1::Event::Mode { mode } => state.power_changed(self.0, matches!(mode, WEnum::Value(zwlr_output_power_v1::Mode::On))),
            // The output went or will not say: frame callbacks still tell
            zwlr_output_power_v1::Event::Failed => power.destroy(),
            _ => {}
        }
    }
}

impl OutputHandler for AppState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    // All three funnel into retarget(), which re-derives the answer from the
    // live output list rather than from the event
    fn new_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        // Held until the startup roundtrip is done; see startup_settled
        if self.startup_settled {
            self.retarget(qh);
        }
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        // Held until the startup roundtrip is done; see startup_settled
        if self.startup_settled {
            self.retarget(qh);
        }
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        // Held until the startup roundtrip is done; see startup_settled
        if self.startup_settled {
            self.retarget(qh);
        }
    }
}

delegate_dispatch2!(AppState);
delegate_registry!(AppState);

impl ProvidesRegistryState for AppState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    // Outputs plugged in or out while running reach OutputState only through
    // this list; without it OutputHandler hears of none of them
    registry_handlers![OutputState];
}

impl CompositorHandler for AppState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    /// Only records that a frame is owed; the loop draws it after dispatch
    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        // A callback from a surface already gone has nothing to draw
        if let Some(v) = self.views.iter_mut().find(|v| &v.surface == surface) {
            v.frame_pending = false;
            v.redraw = true;
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for AppState {
    /// The compositor has taken a layer surface away - normally because its
    /// output was unplugged. That view goes, and the policy runs again
    fn closed(&mut self, _conn: &Connection, qh: &QueueHandle<Self>, layer: &LayerSurface) {
        if let Some(i) = self.views.iter().position(|v| v.layer.wl_surface() == layer.wl_surface()) {
            self.remove_view(i);
            self.retarget(qh);
        }
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // A configure for a surface already replaced, or the bootstrap
        // surface EGL started from, changes nothing drawn
        let Some(i) = self.views.iter().position(|v| v.layer.wl_surface() == layer.wl_surface()) else { return };
        let Self { views, looks, gpu, .. } = self;
        let v = &mut views[i];
        let look = &looks[v.look];
        // Zero on an axis leaves the size to the client; every surface here
        // asks for an explicit one, so keep what is already there
        let granted = (
            if configure.new_size.0 > 0 { configure.new_size.0 } else { v.logical(v.width).max(1) },
            if configure.new_size.1 > 0 { configure.new_size.1 } else { v.logical(v.height).max(1) },
        );
        v.configure(look, granted);
        if debug_enabled() {
            say!("configure {}x{} on {}, drawn at {}x{}", granted.0, granted.1, v.output, v.width, v.height);
        }
        // Built only where GL takes it; a scene builds its own
        let mask = if v.gl.as_ref().is_some_and(|g| g.mask_texture != 0) { v.mask(look) } else { None };
        if let (Some(gpu), Some(vgl)) = (gpu.as_mut(), v.gl.as_mut()) {
            // Resized, not rebuilt: the EGL surface already belongs to this
            // wl_surface, and the next swap allocates at the new size
            vgl.wl_egl.resize(v.width as i32, v.height as i32, 0, 0);
            gpu.make_current(v.id, vgl.egl_surface);
            gpu.bound = None;
            // SAFETY: a context is current; the buffers and texture are this
            // view's own
            unsafe {
                for ((buffer, binding), data) in vgl.storage.iter().zip([1, 3, 4]).zip(&v.curve_buffers) {
                    if *buffer != 0 && !data.is_empty() {
                        look::upload_storage(*buffer, binding, data);
                    }
                }
                if let Some((bits, size)) = mask {
                    view::upload_mask(vgl.mask_texture, &bits, size);
                }
            }
        }
        // Owed rather than drawn here: Hyprland sends a new surface two
        // configures back to back, and drawing on the first commits a frame the
        // second makes stale. The loop draws once the whole batch is in, and
        // the plugin hears once too
        v.redraw = true;
        v.scene_owed = true;
        // Asleep, no frame comes to park on again
        self.idle = self.audio.asleep();
        self.silent_frames = 0;
    }
}
