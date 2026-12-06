use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;

mod bars;
mod colour;
mod curve;
mod wallpaper;

pub use bars::*;
pub use colour::*;
pub use curve::*;
pub use wallpaper::*;
#[derive(Serialize, Deserialize, Debug)]
pub struct Config {
    pub general: GeneralConfig,
    pub bars: BarConfig,
    pub colors: HashMap<String, ConfigColor>,
    pub smoothing: SmoothingConfig,
    /// Absent means "follow nothing".
    pub scheme: Option<SchemeConfig>,
    /// Only read when `general.mode` is `Circle`; absent means every default
    pub circle: Option<CircleConfig>,
    /// Only read when `general.mode` is `Curve`. Keyed by wallpaper content
    /// hash; no entry for the current wallpaper means fall back to bars rather
    /// than draw a path authored for a different image
    pub curves: Option<HashMap<String, CurveConfig>>,
    /// Desktop notifications for errors, crashes and, if asked, starts and
    /// stops. Absent means errors and crashes, sent the automatic way
    pub notify: Option<NotifyConfig>,
    pub wallpaper: Option<WallpaperSource>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FullscreenPolicy {
    Move,
    Pause,
    #[default]
    Ignore,
}

/// `[notify]`: whether, how and for what cavawall raises notifications
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct NotifyConfig {
    pub enabled: Option<bool>,
    pub via: Option<NotifyVia>,
    /// For `via = "command"`: the program and its leading arguments; the
    /// message is appended as the last one
    pub command: Option<Vec<String>>,
    pub events: Option<Vec<NotifyEvent>>,
}

/// How a notification is delivered
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NotifyVia {
    /// notify-send when it is installed, else Hyprland's own
    #[default]
    Auto,
    /// The desktop notification daemon, through notify-send: Caelestia,
    /// mako, dunst, swaync and the rest
    Dbus,
    /// hyprctl notify
    Hyprland,
    Command,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NotifyEvent {
    Start,
    Stop,
    Error,
    Crash,
}

/// Coordinates are authored to four places; f32 widened to f64 is not.
pub fn round_floats(value: &mut toml::Value) {
    match value {
        toml::Value::Float(f) => *f = (*f * 1e4).round() / 1e4,
        toml::Value::Array(a) => a.iter_mut().for_each(round_floats),
        toml::Value::Table(t) => t.iter_mut().for_each(|(_, v)| round_floats(v)),
        _ => {}
    }
}

/// Replace `path` whole: written beside it and renamed over, so a reader sees
/// the old file or the new one, never half of one. Through a symlink to the
/// file it names, which a rename over the link would turn into a copy
///
/// # Errors
/// The directory cannot be made, or the write or the rename failed
pub fn replace_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let (Some(dir), Some(name)) = (real.parent(), real.file_name()) else {
        return Err(std::io::Error::other(format!("{} names no file", path.display())));
    };
    std::fs::create_dir_all(dir)?;
    // Unique to the writer, so two writing at once never share a temp file
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.{}.{n}.tmp", name.to_string_lossy(), std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &real).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Which shape the bars are arranged into
///
/// Startup-only, like the bar count: each mode is its own GL program with its
/// own uniforms and asks for different surface geometry. Changing it re-execs
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Left-to-right along the bottom of the output
    #[default]
    Bars,
    /// Radiating from the centre of a square surface
    Circle,
    /// Along an authored path, each bar on the path's normal
    Curve,
}

/// What to take from the external scheme source rather than from this file
///
/// Additive: a build without this section ignores it and the `role` key
/// inside a colour entry, and renders the static palette and configured bar
/// count. The file is stowed to machines that are not all rebuilt at once
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct SchemeConfig {
    /// Resolve each `[colors]` stop through its `role` against the live
    /// scheme, and re-resolve whenever the scheme changes. Falls back to the
    /// stop's own `hex` for any role the scheme does not carry
    pub colors: Option<bool>,
    /// Take the bar count from `services.visualiserBars` in the shell's
    /// shell.json instead of from `[bars] amount`.
    ///
    /// Startup-only, and not for want of trying: the count is written into the
    /// spawned cava's config at exec time and baked into the GPU index buffer,
    /// so following it live would mean respawning cava and rebuilding buffers.
    /// Colours have no such constraint, which is why only they update live
    pub bars: Option<bool>,
    /// Where the live palette comes from: `caelestia` (the default), `pywal`,
    /// or `file` with `path`. Any JSON works: every colour-valued entry is a
    /// role named by its own key, however deep it sits
    pub source: Option<String>,
    /// The palette file, overriding the source's usual place. `~/` is home
    pub path: Option<String>,
}

/// `[wallpaper]`: how cavawall learns which image is on screen, so it can use
/// that wallpaper's own settings
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct WallpaperSource {
    /// `caelestia` (the default), `swww`, `waypaper`, `file` (a file holding
    /// the path, with `path`), or `command` (prints the path, with `command`)
    pub source: Option<String>,
    pub path: Option<String>,
    pub command: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct GeneralConfig {
    pub framerate: u32,
    /// Absent means `Mode::Bars`, which is what every config predating this
    /// key expects
    pub mode: Option<Mode>,
    pub background_color: ConfigColor,
    pub autosens: Option<bool>,
    pub sensitivity: Option<f32>,
    pub preferred_output: Option<String>,
    /// What to do while a fullscreen window covers the monitor: `move` to a
    /// free one (pausing when none is left), `pause` in place, or `ignore`,
    /// the default. On Hyprland; off costs nothing, not even a socket
    pub on_fullscreen: Option<FullscreenPolicy>,
    /// `nvidia` or `mesa`: load only that EGL driver. Unset, the loader loads
    /// every installed one to find which fits - Mesa's pulls in LLVM, 7 MB of
    /// memory an NVIDIA machine never uses. Set it to the GPU the compositor
    /// renders on
    pub gl_driver: Option<String>,
    /// "mono" or "stereo", passed through to cava's [output] section
    ///
    /// cava defaults to stereo, and in stereo mode it does not give each bar a
    /// distinct frequency band: it splits the bars in half, drawing the LEFT
    /// channel reversed across the left half and the RIGHT channel across the
    /// right half. With near-identical channels - most music - the two halves
    /// come out as mirror images, bass meeting in the middle. That reads as a
    /// symmetric visualiser, which is a look, but it is not what most people
    /// expect from a full-width wallpaper spectrum
    ///
    /// "mono" averages the channels and gives one left-to-right sweep across
    /// every bar
    pub channels: Option<String>,
    /// With channels = "mono": "average" (default), "left" or "right".
    pub mono_option: Option<String>,
    /// What to capture: unset is the default output's monitor, a name ending
    /// in `.monitor` is that sink's monitor, anything else a source by name
    pub audio_source: Option<String>,
    /// Seconds of silence before the analysis sleeps, until the first sound;
    /// 0 never
    pub sleep_timer: Option<u32>,
    /// On Hyprland with cavawall's plugin loaded, it draws the bars inside the
    /// compositor's own frame; false keeps cavawall's own surface
    pub plugin: Option<bool>,
    /// On a scaled monitor, draw at its own pixels so bar edges stay sharp;
    /// false draws the logical size and the compositor scales it up, softer
    pub sharp: Option<bool>,
    /// `all` draws on every monitor from this one process; unset draws on
    /// one, `preferred_output` or the automatic pick
    pub outputs: Option<Outputs>,
    /// Monitors `outputs = "all"` leaves out, by connector name
    pub skip_outputs: Option<Vec<String>>,
    /// With `outputs = "all"`: `wallpaper` gives each monitor its own
    /// wallpaper's settings, `same` gives every monitor the first one's
    pub output_settings: Option<OutputSettings>,
}

/// `general.outputs`
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outputs {
    #[default]
    One,
    All,
}

/// `general.output_settings`
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OutputSettings {
    #[default]
    Wallpaper,
    Same,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SmoothingConfig {
    pub monstercat: Option<f32>,
    pub waves: Option<i32>,
    pub noise_reduction: Option<f32>,
}

/// `$XDG_CONFIG_HOME/cavawall`, else `~/.config/cavawall`: where every
/// cavawall binary looks unless told otherwise
#[must_use]
pub fn config_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
        .unwrap_or_default()
        .join("cavawall")
}

/// config.toml, parsed
///
/// # Errors
/// It will not read or parse, with the file and toml's line and column named
pub fn load_config(path: &std::path::Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::suboptimal_flops, clippy::manual_midpoint, clippy::decimal_bitwise_operands, reason = "tests compare exact values and keep their maths independent of the code they check")]
mod tests;
