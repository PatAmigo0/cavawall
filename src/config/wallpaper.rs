//! One wallpaper's settings file: read, edited and written back whole

use super::*;

/// Per-wallpaper overrides, one file each under `wallpapers/`.
///
/// Named by the wallpaper's content hash, so it survives a rename or a move.
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct WallpaperConfig {
    /// Human label; the filename is a hash and says nothing on its own
    pub name: Option<String>,
    /// True turns cavawall off while this wallpaper is on screen: no surface,
    /// no cava, no GL. The figure below is kept for when it is turned back on
    pub disabled: Option<bool>,
    /// Which figure this wallpaper gets, overriding `general.mode`
    pub mode: Option<Mode>,
    /// Frames per second for this wallpaper, overriding `general.framerate`.
    /// Startup-only, being cava's own rate: a wallpaper switch re-execs
    /// whenever either side has a file, so it applies on the switch
    pub framerate: Option<u32>,
    /// This wallpaper's own gradient, replacing `[colors]`. Stops with a
    /// `role` follow the live palette exactly as there
    pub colors: Option<Palette>,
    pub circle: Option<CircleConfig>,
    pub bars: Option<BarOverride>,
    pub curve: Option<CurveConfig>,
}

impl WallpaperConfig {
    /// Prepended on write; `toml` cannot emit comments itself.
    pub const HEADER: &'static str = "\
# cavawall settings for one wallpaper, keyed by its content hash so the file
# survives a rename or a move. Written by `cavawall tune`; hand edits are fine.
#
#   name      label for you; nothing reads it
#   disabled  true turns cavawall off on this wallpaper: no bars, no cava
#   mode      bars | circle | curve, overriding general.mode in config.toml
#   framerate frames per second, overriding general.framerate
#   colors    this wallpaper's own gradient, base to tip, replacing [colors]:
#             [\"#rrggbb\", { hex = \"#rrggbb\", alpha = 0.5, role = \"mauve\" }]
#   bars      amount, gap, max_height, opacity, matte, left, span, baseline,
#             grow, radius, blocks, mirror, gradient, reveal, reveal_pulse -
#             each falls back to [bars] in config.toml
#   circle    bars, diameter, inner_radius, inner_alpha, outer_alpha, and
#             anchor with margin_x/margin_y, or position = [x, y]
#   curve     bars, height, width or gap, fit, [[curve.occluder]] shapes, and
#             one [[curve.path]] per stretch. A path's own bars is exactly its
#             count; the paths without one share curve.bars by length. A path
#             names what hides it in cut_by and can carry its own colors.
#             Its points run in the order drawn, the first bar at the first;
#             tension, one per point, is 0 for a smooth turn and 1 a corner
#
# Delete this file to go back to config.toml's defaults for this wallpaper.

";

    #[must_use]
    pub fn path(dir: &std::path::Path, key: &str) -> std::path::PathBuf {
        dir.join("wallpapers").join(format!("{key}.toml"))
    }

    /// This wallpaper's settings: `Ok(None)` when it has no file
    ///
    /// # Errors
    /// The file exists but will not read or parse, with the file named
    pub fn load(dir: &std::path::Path, key: &str) -> Result<Option<Self>, String> {
        let path = Self::path(dir, key);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        toml::from_str(&text).map(Some).map_err(|e| format!("{}: {e}", path.display()))
    }

    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.disabled == Some(true)
    }

    /// Turn cavawall off or back on for this wallpaper, editing its file in
    /// place so hand-written comments survive. A file left with nothing in
    /// it is removed
    ///
    /// # Errors
    /// The file will not read, parse or write
    pub fn set_disabled(dir: &std::path::Path, key: &str, off: bool) -> Result<(), String> {
        let path = Self::path(dir, key);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{}: {e}", path.display()))?;
        if off {
            doc.insert("disabled", toml_edit::value(true));
        } else {
            doc.remove("disabled");
        }
        let write = |body: String| replace_file(&path, body.as_bytes()).map_err(|e| format!("{}: {e}", path.display()));
        if doc.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {e}", path.display())),
                _ => Ok(()),
            };
        }
        if text.is_empty() {
            return write(Self::HEADER.to_owned() + &doc.to_string());
        }
        write(doc.to_string())
    }

    /// # Errors
    /// Serialisation or filesystem failure.
    pub fn save(&self, dir: &std::path::Path, key: &str) -> std::io::Result<()> {
        let path = Self::path(dir, key);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut value = toml::Value::try_from(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        round_floats(&mut value);
        let body = toml::to_string(&value)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut doc: toml_edit::DocumentMut =
            body.parse().map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        inline_palettes(doc.as_table_mut());
        if let Some(paths) = doc.get_mut("curve").and_then(|c| c.get_mut("path")).and_then(toml_edit::Item::as_array_of_tables_mut) {
            paths.iter_mut().for_each(inline_palettes);
        }
        replace_file(&path, (Self::HEADER.to_owned() + &doc.to_string()).as_bytes())
    }
}

/// A palette as one line, `colors = [{ hex = .., alpha = .. }, ..]`, where
/// the writer would give every stop a `[[colors]]` block of its own
fn inline_palettes(table: &mut toml_edit::Table) {
    let Some(item) = table.get_mut("colors") else { return };
    let mut stops = match std::mem::take(item) {
        toml_edit::Item::ArrayOfTables(blocks) => blocks.into_array(),
        toml_edit::Item::Value(toml_edit::Value::Array(stops)) => stops,
        other => {
            *item = other;
            return;
        }
    };
    let rank = |k: &str| ["hex", "alpha", "role"].iter().position(|r| *r == k).unwrap_or(3);
    for stop in stops.iter_mut().filter_map(toml_edit::Value::as_inline_table_mut) {
        stop.sort_values_by(|a, _, b, _| rank(a.get()).cmp(&rank(b.get())));
        stop.fmt();
    }
    stops.fmt();
    *item = toml_edit::value(stops);
    if let Some(mut key) = table.key_mut("colors") {
        key.fmt();
    }
}
