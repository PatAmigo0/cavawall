//! A path's spline, sampled into one position and normal per bar

use super::*;

/// One bar's place on the path, as uploaded
///
/// `std140`-friendly by construction: four floats, no padding to reason about
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
pub struct Sample {
    /// Base of the bar, NDC
    pub pos: [f32; 2],
    /// Unit normal the bar grows along, NDC. Also gives the tangent, which is
    /// the perpendicular, so the shader needs no second vector
    pub normal: [f32; 2],
}

/// Control point in normalised output space: x and y in 0..1 from the TOP-LEFT,
/// which is what an image editor reports, plus a bar scale at that point
#[derive(Clone, Copy, Debug)]
pub struct Control {
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    /// Degrees, clockwise from straight up, overriding the tangent-derived
    /// normal here. `None` follows the path
    pub angle: Option<f32>,
    /// How the path turns here: 0 is the even curve, 1 a corner, below 0 a
    /// wider swing. Scales the tangent by `1 - tension`
    pub tension: f32,
}

impl Control {
    /// A point with full-size bars, the path's own normal and an even turn
    #[must_use]
    pub const fn at(x: f32, y: f32) -> Self {
        Self { x, y, scale: 1.0, angle: None, tension: 0.0 }
    }

    /// NDC has y running the other way and both axes spanning -1..1
    pub(crate) const fn to_ndc(self) -> [f32; 2] {
        [fma(self.x, 2.0, -1.0), fma(self.y, -2.0, 1.0)]
    }
}

/// One segment of the path as a cubic per axis, `((a t + b) t + c) t + d`
///
/// Hermite through `p1` and `p2` with the Catmull-Rom tangents scaled by
/// `1 - tension` at each end. It passes through every point, so a point
/// clicked on a ridge stays on the ridge; tension 0 is Catmull-Rom exactly.
/// The coefficients are worked out once per segment, and each step is three
/// fused multiply-adds per axis
#[derive(Clone, Copy)]
pub(super) struct Span {
    a: [f32; 2],
    b: [f32; 2],
    c: [f32; 2],
    d: [f32; 2],
}

impl Span {
    pub(super) fn new(p: [[f32; 2]; 4], tension: [f32; 2]) -> Self {
        let (k1, k2) = (0.5 * (1.0 - tension[0]), 0.5 * (1.0 - tension[1]));
        let mut s = Self { a: [0.0; 2], b: [0.0; 2], c: [0.0; 2], d: [0.0; 2] };
        for i in 0..2 {
            let m1 = k1 * (p[2][i] - p[0][i]);
            let m2 = k2 * (p[3][i] - p[1][i]);
            let chord = p[2][i] - p[1][i];
            s.a[i] = fma(-2.0, chord, m1 + m2);
            s.b[i] = fma(3.0, chord, -fma(2.0, m1, m2));
            s.c[i] = m1;
            s.d[i] = p[1][i];
        }
        s
    }

    pub(super) fn at(&self, t: f32) -> [f32; 2] {
        [0, 1].map(|i| fma(fma(fma(self.a[i], t, self.b[i]), t, self.c[i]), t, self.d[i]))
    }

    /// The derivative in `t`: which way the path runs here
    fn tangent(&self, t: f32) -> [f32; 2] {
        [0, 1].map(|i| fma(fma(3.0 * self.a[i], t, 2.0 * self.b[i]), t, self.c[i]))
    }
}

/// `a` to `b` in degrees by `t`, the short way round
pub(super) fn lerp_degrees(a: f32, b: f32, t: f32) -> f32 {
    fma((b - a + 180.0).rem_euclid(360.0) - 180.0, t, a)
}

/// One step along the densified spline
#[derive(Clone, Copy)]
pub(super) struct Step {
    pub(super) pos: [f32; 2],
    /// The spline's own direction, NDC and unnormalised; zero where a corner
    /// stops it
    tangent: [f32; 2],
    scale: f32,
    /// An angle override and how much of it holds: all of it between two
    /// points that both set one, fading out toward a point that sets none
    angle: Option<(f32, f32)>,
}

/// Dense polyline along the spline, with the per-point scale carried through
///
/// Endpoints are duplicated, not wrapped: an open curve, so wrapping would
/// bend its ends toward each other across the screen. Every span ends on a
/// step of its own, so no chord crosses from one span into the next
pub(super) fn densify(controls: &[Control], per_segment: usize) -> Vec<Step> {
    let n = controls.len();
    let mut out = Vec::with_capacity((n - 1) * (per_segment + 1));
    for i in 0..n - 1 {
        let (c1, c2) = (controls[i], controls[i + 1]);
        let span = Span::new(
            [controls[i.saturating_sub(1)].to_ndc(), c1.to_ndc(), c2.to_ndc(), controls[(i + 2).min(n - 1)].to_ndc()],
            [c1.tension, c2.tension],
        );
        for step in 0..=per_segment {
            let t = step as f32 / per_segment as f32;
            // Overrides on both ends blend into each other; one alone fades
            // into the path toward the other end
            let angle = match (c1.angle, c2.angle) {
                (None, None) => None,
                (Some(a), None) => Some((a, 1.0 - t)),
                (None, Some(b)) => Some((b, t)),
                (Some(a), Some(b)) => Some((lerp_degrees(a, b, t), 1.0)),
            };
            out.push(Step { pos: span.at(t), tangent: span.tangent(t), scale: lerp(c1.scale, c2.scale, t), angle });
        }
    }
    out
}

/// A densified path plus its cumulative arc length, measured in the y-up
/// PIXEL frame rather than in NDC
///
/// NDC is square and the screen is not, so measuring there spaces bars evenly
/// in NDC and unevenly on screen. Built once so `build` can weigh a path
/// before sampling it
pub(super) struct Arc {
    dense: Vec<Step>,
    acc: Vec<f32>,
    pub(super) total: f32,
}

pub(super) fn arc(controls: &[Control], aspect: f32) -> Arc {
    let dense = densify(controls, 16);
    let mut acc = Vec::with_capacity(dense.len());
    let mut total = 0.0f32;
    acc.push(0.0f32);
    for w in dense.windows(2) {
        let (a, b) = (w[0].pos, w[1].pos);
        let dx = (b[0] - a[0]) * aspect;
        total += fma(dx, dx, (b[1] - a[1]).powi(2)).sqrt();
        acc.push(total);
    }
    Arc { dense, acc, total }
}

/// `count` samples spaced evenly BY ARC LENGTH, not by parameter
///
/// Even in t bunches bars wherever control points sit close together, which on
/// a hand-drawn ridge is where the detail is
///
/// `aspect` is the output's width / height. A normal perpendicular in NDC is
/// NOT perpendicular on screen, so normals are taken in a y-up PIXEL frame -
/// the frame the editor's preview draws in
///
/// Returns each bar's base, its unit normal, and the scale interpolated there
#[must_use]
pub fn resample(
    controls: &[Control],
    count: u32,
    flip: bool,
    upright: bool,
    aspect: f32,
) -> Vec<(Sample, f32)> {
    let count = count.max(1) as usize;
    if controls.len() < 2 {
        let p = controls.first().map_or([0.0, 0.0], |c| c.to_ndc());
        let s = controls.first().map_or(1.0, |c| c.scale);
        return vec![(Sample { pos: p, normal: [0.0, 1.0] }, s); count];
    }
    sample_arc(&arc(controls, aspect), count, flip, upright, aspect)
}

pub(super) fn sample_arc(a: &Arc, count: usize, flip: bool, upright: bool, aspect: f32) -> Vec<(Sample, f32)> {
    let (dense, acc, total) = (&a.dense, &a.acc, a.total);
    let mut out = Vec::with_capacity(count);
    let mut cursor = 0usize;
    for i in 0..count {
        // Centre of the i-th slot, so the first and last bars sit inside the
        // curve rather than exactly on its ends
        let target = total * (i as f32 + 0.5) / count as f32;
        while cursor + 2 < dense.len() && acc[cursor + 1] < target {
            cursor += 1;
        }
        let seg = (acc[cursor + 1] - acc[cursor]).max(f32::EPSILON);
        let t = ((target - acc[cursor]) / seg).clamp(0.0, 1.0);
        let (a, b) = (dense[cursor], dense[cursor + 1]);
        let pos = [lerp(a.pos[0], b.pos[0], t), lerp(a.pos[1], b.pos[1], t)];
        // Straight rectangles rising from the path, or leaning with it
        let natural = if upright { [0.0, 1.0] } else { path_normal(a, b, t, aspect) };
        let angle = match (a.angle, b.angle) {
            (Some((x, wa)), Some((y, wb))) => Some((lerp_degrees(x, y, t), lerp(wa, wb, t))),
            // Only where two spans join, which no bar lands on
            (one, other) => one.or(other),
        };
        // Direction first, THEN flip, applied uniformly - an angle override
        // included. Degrees clockwise from up, so 0 is [0,1] and 90 is [1,0]
        let mut normal = angle.map_or(natural, |(deg, w)| {
            lerp_degrees(natural[0].atan2(natural[1]).to_degrees(), deg, w).to_radians().sin_cos().into()
        });
        if flip {
            normal = [-normal[0], -normal[1]];
        }
        out.push((Sample { pos, normal }, lerp(a.scale, b.scale, t)));
    }
    out
}

/// The normal the path gives at `t` between two steps, in the y-up pixel frame
///
/// From the spline's tangent, which turns smoothly along a span where its
/// chords turn in jumps. The chord stands in where a corner stops the
/// tangent, and straight up where even that has no length
fn path_normal(a: Step, b: Step, t: f32, aspect: f32) -> [f32; 2] {
    let normal = |v: [f32; 2]| {
        let (dx, dy) = (v[0] * aspect, v[1]);
        let len = fma(dx, dx, dy * dy).sqrt();
        (len > f32::EPSILON).then(|| [-dy / len, dx / len])
    };
    normal([lerp(a.tangent[0], b.tangent[0], t), lerp(a.tangent[1], b.tangent[1], t)])
        .or_else(|| normal([b.pos[0] - a.pos[0], b.pos[1] - a.pos[1]]))
        .unwrap_or([0.0, 1.0])
}

/// One stretch of path, resolved from config into what the sampler needs
#[derive(Clone, Debug, Default)]
pub struct PathSpec {
    pub controls: Box<[Control]>,
    /// Exactly this many bars, rather than a share of the total by length
    pub bars: Option<u32>,
    /// Reach of a full-volume bar and its width, both NDC, before the
    /// per-point scale
    pub reach: f32,
    pub width: f32,
    /// Space between neighbouring bars, a fraction of a bar; set, it sizes
    /// the bars from their spacing and `width` is not read
    pub gap: Option<f32>,
    pub flip: bool,
    pub upright: bool,
    /// The occluders that cut this path, one bit each
    pub mask: u16,
    /// Which uploaded palette its bars are drawn in; 0 is the wallpaper's
    pub palette: u16,
}

impl PathSpec {
    /// A path as written, with the curve's own values as its defaults
    ///
    /// `[x, y]` or `[x, y, scale]` plus an optional angle; a short entry is a
    /// config typo, and skipping it beats rendering a bar at the origin.
    /// `tension` pairs with `points` by index
    #[must_use]
    pub fn from_config(path: &PathConfig, curve: &CurveConfig, mask: u16, palette: u16) -> Self {
        let tension = path.tension.as_deref().unwrap_or_default();
        Self {
            controls: path
                .points
                .iter()
                .enumerate()
                .filter(|(_, p)| crate::config::usable_point(p))
                .map(|(i, p)| Control {
                    x: p[0],
                    y: p[1],
                    // A scale or an angle that is no number is as good as unset
                    scale: p.get(2).copied().filter(|s| s.is_finite()).unwrap_or(1.0).max(0.0),
                    angle: p.get(3).copied().filter(|a| a.is_finite()),
                    tension: tension.get(i).copied().filter(|t| t.is_finite()).unwrap_or(0.0).clamp(-1.0, 1.0),
                })
                .collect(),
            bars: path.bars,
            // NDC spans 2.0, so a fraction of the output is twice that
            reach: path.height.or(curve.height).unwrap_or(0.18).clamp(0.0, 1.0) * 2.0,
            width: path.width.or(curve.width).unwrap_or(0.006).clamp(0.0, 1.0) * 2.0,
            gap: path.gap.or(curve.gap).filter(|g| g.is_finite()).map(|g| g.clamp(0.0, 10.0)),
            flip: path.flip.or(curve.flip).unwrap_or(false),
            upright: path.upright.or(curve.upright).unwrap_or(false),
            mask,
            palette,
        }
    }
}
