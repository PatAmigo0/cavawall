//! The [curve] table: the paths bars stand on and the occluders that hide
//! them

use super::*;

/// One authored path, tied to the wallpaper it was drawn against
///
/// Keyed by the wallpaper's CONTENT hash, not its filename: a hash survives a
/// rename or a move of the collection
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct CurveConfig {
    /// Control points in normalised image coordinates, x and y both 0..1,
    /// origin top left. An optional third component scales the bars there,
    /// which is how a distant stretch of ridge carries shorter, thinner ones
    ///
    /// The single-path shorthand; several disconnected stretches write a
    /// `[[curves.<key>.path]]` block each. Points run in the order written,
    /// the first bar at the first point, whichever way the path goes
    pub points: Option<Vec<Vec<f32>>>,
    /// How the path turns at each point, by index: 0 or absent is the even
    /// curve, 1 a corner, below 0 a wider swing
    pub tension: Option<Vec<f32>>,
    /// How far a full-volume bar reaches along the normal, as a fraction of
    /// the output height
    pub height: Option<f32>,
    /// Bar width as a fraction of the output width, before the per-point
    /// scale is applied
    pub width: Option<f32>,
    /// Space between neighbouring bars as a fraction of a bar, as `[bars]
    /// gap`; set, it sizes the bars from their spacing and `width` is not read
    pub gap: Option<f32>,
    /// Flip which side of the path the bars grow toward
    pub flip: Option<bool>,
    /// Keep bars vertical instead of turning them onto the path's normal.
    /// Straight rectangles rising from the ridge rather than leaning with it
    pub upright: Option<bool>,
    /// Several disconnected paths, each with its own shape and its own bar
    /// geometry - two ridges at different distances want different reaches.
    /// Present, it replaces the fields above; absent, they are the one path
    pub path: Option<Vec<PathConfig>>,
    /// Bars shared by length between the paths that set no count of their
    /// own; a path's own count is added on top, never taken from here. Unset,
    /// this wallpaper's `[bars] amount`, the shell's or config.toml's applies
    pub bars: Option<u32>,
    /// Silhouette to hide behind: `[[x, y], ...]` in the same coordinates as
    /// `points`. Anything BELOW it is discarded, so bars rise from behind a
    /// ridge rather than being placed to look as though they do
    ///
    /// The one-shape form, cutting every path; `occluder` is the general one
    pub occlude: Option<Vec<Vec<f32>>>,
    /// Named shapes bars hide behind. A path names the ones that cut it in
    /// `cut_by`; one that names none is cut by all of them
    pub occluder: Option<Vec<OccluderConfig>>,
    /// How the wallpaper covers the output. Points are authored on the IMAGE
    /// and have to be cropped onto the screen the same way the image itself
    /// is, or a curve lands beside the ridge it was drawn on
    pub fit: Option<FitMode>,
}

/// How the wallpaper is laid onto the output, which decides where a point
/// drawn on the image ends up on the screen
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FitMode {
    /// Scaled to cover the output and centre-cropped, which is what a
    /// wallpaper daemon does by default
    #[default]
    Cover,
    /// The image is treated as already output-shaped. Correct for a daemon
    /// told to stretch, and what every curve authored before this assumed
    Stretch,
}

/// One stretch of path. Everything about a bar's geometry lives here, so two
/// paths on the same wallpaper can differ in reach, width and lean
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct PathConfig {
    /// As `CurveConfig::points`.
    pub points: Vec<Vec<f32>>,
    /// As `CurveConfig::tension`
    pub tension: Option<Vec<f32>>,
    /// Exactly this many bars on this path, instead of a share of
    /// `CurveConfig::bars`. A short foreground ridge can want more bars than a
    /// long distant one
    pub bars: Option<u32>,
    /// This path's own gradient; absent uses the wallpaper's
    pub colors: Option<Palette>,
    pub height: Option<f32>,
    pub width: Option<f32>,
    pub gap: Option<f32>,
    pub flip: Option<bool>,
    pub upright: Option<bool>,
    /// This path's own silhouette; absent falls back to the curve's
    pub occlude: Option<Vec<Vec<f32>>>,
    /// False leaves this path unclipped, ignoring every silhouette
    pub clip: Option<bool>,
    /// The occluders that cut this path, by name. Absent is every one of
    /// them; empty is none. Several cut by their union
    pub cut_by: Option<Vec<String>>,
}

/// A point a path or an occluder can use: x and y both there and finite.
/// TOML reads `nan` and `inf` as numbers
#[must_use]
pub const fn usable_point(p: &[f32]) -> bool {
    p.len() >= 2 && p[0].is_finite() && p[1].is_finite()
}

impl PathConfig {
    /// Two usable points or more: anything less draws nothing and takes no bars
    #[must_use]
    pub fn is_drawn(&self) -> bool {
        self.points.iter().filter(|p| usable_point(p)).count() >= 2
    }
}

/// A shape bars hide behind, shared by every path that names it
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct OccluderConfig {
    /// What paths call it; also its label in the editor
    pub name: Option<String>,
    /// `[x, y]` in the same image coordinates as a path's points
    pub points: Vec<Vec<f32>>,
    pub shape: Option<OccluderShape>,
}

/// How an occluder's outline becomes an area
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OccluderShape {
    /// Closed straight down to the bottom edge: a ridge or a skyline, hiding
    /// everything beneath it
    #[default]
    Skyline,
    /// Closed on itself: a tree, a rock, anything with sky below it too. An
    /// outline that crosses itself is filled by parity, so it can have holes
    Closed,
}

/// Occluders, resolved: every shape and the set that cuts each path
#[derive(Debug, Default, PartialEq)]
pub struct Occlusion<'a> {
    /// In bit order: shape `i` is bit `1 << i` of a path's mask
    pub shapes: Vec<(&'a [Vec<f32>], OccluderShape)>,
    /// One per path of `CurveConfig::paths`, in order
    pub masks: Vec<u16>,
}

/// Shapes past this are dropped: the mask a bar tests is sixteen bits
pub const MAX_OCCLUDERS: usize = 16;

impl CurveConfig {
    /// The bars drawn paths ask for by name, and whether any drawn path
    /// names none and so shares the curve's count
    ///
    /// The total cava is told to produce is the first, plus the shared count
    /// when the second holds
    #[must_use]
    pub fn counts(&self) -> (u32, bool) {
        self.paths().iter().filter(|p| p.is_drawn()).fold((0, false), |(own, shares), p| match p.bars {
            Some(n) => (own.saturating_add(n), shares),
            None => (own, true),
        })
    }

    /// Some path has two points to draw between
    #[must_use]
    pub fn is_drawable(&self) -> bool {
        self.paths().iter().any(PathConfig::is_drawn)
    }

    /// The paths to draw, however they were written
    ///
    /// Borrowed where they exist, synthesised only for the single-path
    /// shorthand, which shares the curve's `bars` like any path with no count
    #[must_use]
    pub fn paths(&self) -> Cow<'_, [PathConfig]> {
        match &self.path {
            Some(paths) if !paths.is_empty() => Cow::Borrowed(paths),
            _ => Cow::Owned(vec![PathConfig {
                points: self.points.clone().unwrap_or_default(),
                tension: self.tension.clone(),
                bars: None,
                colors: None,
                height: self.height,
                width: self.width,
                gap: self.gap,
                flip: self.flip,
                upright: self.upright,
                // The shorthand is one path; its silhouette is the curve's
                occlude: None,
                clip: None,
                cut_by: None,
            }]),
        }
    }

    /// Every shape and which of them cut each path, one form for all three ways
    /// a config can say it: named `occluder`s, the one-shape `occlude`, and a
    /// path's own `occlude`
    ///
    /// A path's own `occlude` cuts only that path. `clip = false` is cut by
    /// nothing. Otherwise `cut_by` names the shapes, and without it every
    /// shared shape applies. Shapes with fewer than two points are dropped,
    /// and so is every name that matches none
    #[must_use]
    pub fn occlusion(&self) -> Occlusion<'_> {
        let drawn = |p: &[Vec<f32>]| p.iter().filter(|v| usable_point(v)).count() >= 2;
        let mut shapes = Vec::new();
        let mut names: Vec<Option<&str>> = Vec::new();
        for o in self.occluder.iter().flatten().filter(|o| drawn(&o.points)) {
            shapes.push((o.points.as_slice(), o.shape.unwrap_or_default()));
            names.push(o.name.as_deref());
        }
        if let Some(pts) = self.occlude.as_deref().filter(|p| drawn(p)) {
            shapes.push((pts, OccluderShape::Skyline));
            names.push(None);
        }
        shapes.truncate(MAX_OCCLUDERS);
        let bit = |i: usize| if i < MAX_OCCLUDERS { 1u16 << i } else { 0 };
        let shared = (0..shapes.len()).fold(0u16, |m, i| m | bit(i));

        // The single-path shorthand has no silhouette of its own: every
        // shared shape cuts it
        let paths = match &self.path {
            Some(paths) if !paths.is_empty() => paths.as_slice(),
            _ => return Occlusion { shapes, masks: vec![shared] },
        };
        let mut masks = Vec::with_capacity(paths.len());
        for p in paths {
            let own = p.occlude.as_deref().filter(|o| drawn(o));
            let mask = if p.clip == Some(false) {
                0
            } else if let Some(cut_by) = &p.cut_by {
                cut_by
                    .iter()
                    .filter_map(|n| names.iter().position(|m| *m == Some(n.as_str())))
                    .fold(0, |m, i| m | bit(i))
            } else if let Some(own) = own {
                shapes.push((own, OccluderShape::Skyline));
                names.push(None);
                bit(shapes.len() - 1)
            } else {
                shared
            };
            masks.push(mask);
        }
        shapes.truncate(MAX_OCCLUDERS);
        Occlusion { shapes, masks }
    }
}
