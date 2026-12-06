//! Pixels against the compositor's logical units, and where bars and the
//! circle sit on a surface

use crate::*;

/// Bar width and stride in NDC, both fixed until a re-exec
///
/// Handed to the vertex shader as uniforms, so a bar's geometry
/// be one instance of a unit quad rather than four vertices in a buffer
pub fn bar_geometry(bar_count: u32, gap: f32) -> (f32, f32) {
    let bars = bar_count as f32;
    // NDC is 2.0 wide, shared by `bars` bars and `bars - 1` gaps of `gap` bars
    let bar_width = 2.0 / fma(bars - 1.0, gap, bars);
    // Left edge to the next left edge
    (bar_width, bar_width * (1.0 + gap))
}

/// Pixels per logical pixel across an output: its current mode's width, the
/// panel's way round, over its logical width
pub fn output_scale(mode: (i32, i32), logical_width: i32, transform: wl_output::Transform) -> f64 {
    use wl_output::Transform as T;
    if logical_width <= 0 {
        return 1.0;
    }
    let pixels = if matches!(transform, T::_90 | T::_270 | T::Flipped90 | T::Flipped270) { mode.1 } else { mode.0 };
    f64::from(pixels) / f64::from(logical_width)
}

/// `v` logical pixels in a surface's own, `scale` of them to each
pub fn to_px(v: u32, scale: f64) -> u32 {
    (f64::from(v) * scale).round() as u32
}

/// `v` of a surface's own pixels in logical ones. Undoes `to_px` exactly at a
/// scale of 1 or more, which the plugin's region and a configure rely on
pub fn to_logical(v: u32, scale: f64) -> u32 {
    (f64::from(v) / scale).round() as u32
}

/// `[circle]` with every default filled in, so the GL setup and the placement
/// path both read plain values rather than `Option`s
#[derive(Clone, Copy)]
pub struct CircleGeom {
    /// Surface edge in logical pixels, before it is clamped to the output
    pub diameter: u32,
    /// Fraction of the radius the bars start at. The hole in the middle
    pub inner_radius: f32,
    pub inner_alpha: f32,
    pub outer_alpha: f32,
    pub anchor: CircleAnchor,
    /// Distance from the anchored edges, logical pixels
    pub margin: (u32, u32),
    /// Centre as fractions of the output; overrides anchor and margin
    pub position: Option<(f32, f32)>,
}

impl CircleGeom {
    /// Top and left margins that put a `d`-wide circle where `anchor` says, on
    /// an output `w` x `h`. Both are what `set_margin` wants alongside an
    /// `Anchor::TOP | Anchor::LEFT` surface
    ///
    /// Centring is computed here rather than left to the compositor, so every
    /// anchor takes the same path
    pub fn margins_for(&self, d: u32, w: u32, h: u32) -> (i32, i32) {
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
    pub fn from_config(c: Option<&CircleConfig>) -> Self {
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
