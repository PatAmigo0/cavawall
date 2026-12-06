//! How bars look: the [bars] and [circle] tables, and what a wallpaper's
//! settings override of them

use super::*;

/// Per-wallpaper bar overrides; each field optional so one can be set alone.
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct BarOverride {
    pub amount: Option<u32>,
    pub gap: Option<f32>,
    pub max_height: Option<f32>,
    pub opacity: Option<f32>,
    pub matte: Option<f32>,
    pub left: Option<f32>,
    pub span: Option<f32>,
    pub baseline: Option<f32>,
    pub grow: Option<Grow>,
    pub radius: Option<f32>,
    pub mirror: Option<bool>,
    pub blocks: Option<u32>,
    pub gradient: Option<GradientAxis>,
    pub reveal: Option<f32>,
    pub reveal_pulse: Option<bool>,
    /// The recipe cavawall-tune baked the reveal image from, kept so the
    /// next edit starts from it. The renderer reads only the image
    pub reveal_source: Option<String>,
    pub reveal_filter: Option<String>,
}

impl BarOverride {
    #[must_use]
    pub fn apply(&self, base: &BarConfig) -> BarConfig {
        BarConfig {
            amount: self.amount.unwrap_or(base.amount),
            gap: self.gap.unwrap_or(base.gap),
            max_height: self.max_height.or(base.max_height),
            opacity: self.opacity.or(base.opacity),
            matte: self.matte.or(base.matte),
            left: self.left.or(base.left),
            span: self.span.or(base.span),
            baseline: self.baseline.or(base.baseline),
            grow: self.grow.or(base.grow),
            radius: self.radius.or(base.radius),
            mirror: self.mirror.or(base.mirror),
            blocks: self.blocks.or(base.blocks),
            gradient: self.gradient.or(base.gradient),
            reveal: self.reveal.or(base.reveal),
            reveal_pulse: self.reveal_pulse.or(base.reveal_pulse),
            reveal_dir: base.reveal_dir.clone(),
        }
    }
}

/// Which way a row of bars grows from its baseline
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Grow {
    #[default]
    Up,
    /// Hanging from the baseline, for a row along the top
    Down,
}

/// What the gradient runs along: each bar from base to tip, or the whole row
/// from its first bar to its last
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GradientAxis {
    #[default]
    Height,
    Row,
}

/// Where a circle sits on the output
///
/// Anchor plus margin, not an offset from the centre: "top-right, 80px in"
/// survives a resolution change where a pixel offset does not
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CircleAnchor {
    #[default]
    Center,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Geometry and shading for `Mode::Circle`.
///
/// Every field is optional: the section can be written a key at a time, and a
/// config carrying it loads on a build without the mode
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct CircleConfig {
    /// Surface edge length in logical pixels. The surface is square, which is
    /// what keeps NDC square and the circle round without an aspect uniform
    pub diameter: Option<u32>,
    /// Where a bar starts, as a fraction of the radius. The hole in the middle
    pub inner_radius: Option<f32>,
    /// Alpha multiplier at the inner edge, blended to `outer_alpha` at the tip
    pub inner_alpha: Option<f32>,
    /// Alpha multiplier at a full-volume bar's tip
    pub outer_alpha: Option<f32>,
    /// Which point of the output the circle is pinned to
    pub anchor: Option<CircleAnchor>,
    /// Bar count for this mode only; see the note on `CurveConfig::bars`.
    pub bars: Option<u32>,
    /// Distance from the anchored edges, logical pixels. Ignored on an axis
    /// the anchor centres - "top" centres horizontally, so margin_x does
    /// nothing there
    pub margin_x: Option<u32>,
    pub margin_y: Option<u32>,
    /// The centre as `[x, y]` fractions of the output, origin top left.
    /// Overrides `anchor` and the margins, for a circle placed by hand
    pub position: Option<[f32; 2]>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BarConfig {
    pub amount: u32,
    pub gap: f32,
    pub max_height: Option<f32>,
    /// One multiplier over the final alpha, in every mode, on top of whatever
    /// alpha the colour stops already carry. Absent means 1.0
    pub opacity: Option<f32>,
    /// How far each bar is mixed toward one flat tone, 0 for the gradient as
    /// written and 1 for the palette flattened to its own mean. A matte
    /// finish: the ramp stops reading as something lit
    pub matte: Option<f32>,
    /// Where the row sits, as fractions of the output. Unset, it runs the full
    /// width along the bottom. `left` and `span` are its horizontal extent;
    /// `baseline` is where the bars stand, from the top
    pub left: Option<f32>,
    pub span: Option<f32>,
    pub baseline: Option<f32>,
    pub grow: Option<Grow>,
    /// Rounds each bar's tip, as a fraction of its width: 0.5 is a full
    /// semicircle. Bars and curve only; a circle's bars are wedges. Zero or
    /// absent compiles the rounding out of the shader altogether
    pub radius: Option<f32>,
    /// Bars reach both ways from their line, mirrored. Bars and curve; twice
    /// the pixels of a plain row
    pub mirror: Option<bool>,
    /// Splits each bar into this many segments at full height, LED style.
    /// Zero or absent draws solid bars
    pub blocks: Option<u32>,
    /// `row` runs the gradient along the row instead of up each bar
    pub gradient: Option<GradientAxis>,
    /// How far bars show the wallpaper's reveal image instead of the
    /// gradient, 0 to 1: an x-ray through the bars. The image is
    /// `wallpapers/<key>.reveal.qoi`, written by cavawall-tune. Zero, absent,
    /// or no image compiles it out
    pub reveal: Option<f32>,
    /// The reveal follows each bar's loudness: quiet bars keep the gradient,
    /// loud ones show the picture
    pub reveal_pulse: Option<bool>,
    /// Where cavawall-tune keeps x-ray pictures, one per wallpaper named
    /// after it. `~/` is home. Absent is ~/Pictures/cavawall-xray
    pub reveal_dir: Option<String>,
}
