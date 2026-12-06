//! The control socket: what cavawallctl asks for, and the status it reads

use super::*;

impl AppState {
    /// Answer one client. Orders that replace or end the process do not return
    pub(crate) fn serve_control(&mut self, stream: &std::os::unix::net::UnixStream) {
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
                self.reexec_with(output.as_deref().map_or(process::Pin::Clear, process::Pin::Set), &[]);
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
}
