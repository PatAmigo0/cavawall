//! Which monitors show a view, and making and dropping views as monitors
//! come and go

use super::*;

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

impl AppState {
    /// View `i`'s monitor went dark or lit again. Nothing drawn there shows
    /// while dark, so it draws nothing, and capture waits once every one is
    pub(crate) fn monitor_shows(&mut self, i: usize, on: bool) {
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
            let key = cavawall::wallpaper::shown().on(output).and_then(wallpaper::content_key);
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
    pub(crate) fn retarget(&mut self, qh: &QueueHandle<Self>) {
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
        let scale = geometry::output_scale(mode.dimensions, logical, info.transform);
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
    pub(crate) fn remove_view(&mut self, i: usize) {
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
}
