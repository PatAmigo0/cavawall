//! Turning authored control points into one GPU sample per bar
//!
//! Runs on configure, never per frame: the result is a static buffer the
//! vertex shader indexes by `gl_InstanceID`, so a curve costs what a straight
//! row costs - one float per bar per frame, and no path maths in `draw()`

use crate::config::{CurveConfig, PaletteSlot, PathConfig};
use crate::math::{fma, lerp};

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
struct Span {
    a: [f32; 2],
    b: [f32; 2],
    c: [f32; 2],
    d: [f32; 2],
}

impl Span {
    fn new(p: [[f32; 2]; 4], tension: [f32; 2]) -> Self {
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

    fn at(&self, t: f32) -> [f32; 2] {
        [0, 1].map(|i| fma(fma(fma(self.a[i], t, self.b[i]), t, self.c[i]), t, self.d[i]))
    }

    /// The derivative in `t`: which way the path runs here
    fn tangent(&self, t: f32) -> [f32; 2] {
        [0, 1].map(|i| fma(fma(3.0 * self.a[i], t, 2.0 * self.b[i]), t, self.c[i]))
    }
}

/// `a` to `b` in degrees by `t`, the short way round
fn lerp_degrees(a: f32, b: f32, t: f32) -> f32 {
    fma((b - a + 180.0).rem_euclid(360.0) - 180.0, t, a)
}

/// One step along the densified spline
#[derive(Clone, Copy)]
struct Step {
    pos: [f32; 2],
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
fn densify(controls: &[Control], per_segment: usize) -> Vec<Step> {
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
struct Arc {
    dense: Vec<Step>,
    acc: Vec<f32>,
    total: f32,
}

fn arc(controls: &[Control], aspect: f32) -> Arc {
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

fn sample_arc(a: &Arc, count: usize, flip: bool, upright: bool, aspect: f32) -> Vec<(Sample, f32)> {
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

/// One bar, ready for the GPU: base, normal, and the reach and width already
/// multiplied by the per-point scale
///
/// The scale is folded in here because the shader has no per-path anything,
/// just one bar after another - down to which occluders cut it
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bar {
    pub pos: [f32; 2],
    /// Unit normal, the direction the bar grows in
    pub normal: [f32; 2],
    pub reach: f32,
    pub width: f32,
    pub mask: u16,
    pub palette: u16,
}

/// A shape bars hide behind, in image coordinates
#[derive(Clone, Debug, Default)]
pub struct Occluder {
    pub points: Box<[Control]>,
    /// Closed on itself, rather than down to the bottom edge
    pub closed: bool,
}

impl Occluder {
    /// The outline as a polygon in the output's NDC. A skyline gains two
    /// corners on the bottom edge, so it covers everything beneath it
    #[must_use]
    pub fn polygon(&self, fit: Fit) -> Vec<[f32; 2]> {
        if self.points.len() < 2 {
            return Vec::new();
        }
        let mut out: Vec<[f32; 2]> = Vec::with_capacity(self.points.len() + 2);
        out.extend(self.points.iter().map(|c| {
            let m = fit.map([c.x, c.y]);
            Control { x: m[0], y: m[1], ..*c }.to_ndc()
        }));
        if !self.closed {
            let (first, last) = (out[0][0], out[out.len() - 1][0]);
            out.push([last, -1.0]);
            out.push([first, -1.0]);
        }
        out
    }
}

/// An occluder mask, `w` by `h` texels from the bottom row up, a bit per
/// occluder as the curve stage tests it: a byte a texel for up to eight
/// occluders, two past that
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mask {
    Narrow(Vec<u8>),
    Wide(Vec<u16>),
}

impl Mask {
    /// The texels as the GPU takes them, native order
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        match self {
            // SAFETY: u8 has no alignment or validity requirement, and the
            // slice covers exactly the texels' own bytes
            Self::Wide(t) => unsafe { std::slice::from_raw_parts(t.as_ptr().cast(), std::mem::size_of_val(t.as_slice())) },
            Self::Narrow(t) => t,
        }
    }

    /// Texel `i`'s bits
    #[must_use]
    pub fn texel(&self, i: usize) -> u16 {
        match self {
            Self::Wide(t) => t[i],
            Self::Narrow(t) => u16::from(t[i]),
        }
    }
}

/// A texel type a mask is made of
trait Texel: Copy + Default + PartialEq + std::ops::BitXorAssign {
    fn bit(i: usize) -> Self;
}

impl Texel for u8 {
    fn bit(i: usize) -> Self {
        1 << i
    }
}

impl Texel for u16 {
    fn bit(i: usize) -> Self {
        1 << i
    }
}

/// One outline edge in texel space: the rows whose centres it spans, where it
/// crosses the first of them and its slope
struct MaskEdge {
    first: usize,
    past: usize,
    at: (f32, f32),
    dx_dy: f32,
    bit: usize,
}

/// Every occluder filled in, `w` by `h` texels from the bottom row up. `map`
/// takes the output's NDC into the surface's, as the bars' PathScale and
/// PathOffset do
///
/// A texel takes an occluder's bit when its centre lies inside that outline
/// by parity, so an outline that crosses itself, or winds back on itself as
/// a ridge does, is still one shape
#[must_use]
pub fn occluder_mask(occluders: &[Occluder], fit: Fit, size: (u32, u32), map: ([f32; 2], [f32; 2])) -> Mask {
    let shapes = &occluders[..occluders.len().min(16)];
    if shapes.len() <= 8 { Mask::Narrow(fill::<u8>(shapes, fit, size, map)) } else { Mask::Wide(fill::<u16>(shapes, fit, size, map)) }
}

/// The fill, a row at a time over every occluder at once. Each row's
/// crossings are taken left to right with a running XOR of their bits, which
/// is every occluder's parity at once, and a texel takes the running value
/// at its centre. Rows nothing crosses are never written: the mask starts as
/// zero pages
fn fill<T: Texel>(occluders: &[Occluder], fit: Fit, (w, h): (u32, u32), map: ([f32; 2], [f32; 2])) -> Vec<T> {
    let (cols, rows) = (w as usize, h as usize);
    let mut mask = vec![T::default(); cols * rows];
    let ([sx, sy], [ox, oy]) = map;
    let (half_w, half_h) = (w as f32 * 0.5, h as f32 * 0.5);
    let mut edges = Vec::new();
    for (i, o) in occluders.iter().enumerate() {
        let poly: Vec<(f32, f32)> = o
            .polygon(fit)
            .iter()
            .map(|p| (fma(fma(p[0], sx, ox), half_w, half_w), fma(fma(p[1], sy, oy), half_h, half_h)))
            .collect();
        if poly.len() < 3 {
            continue;
        }
        for (j, &a) in poly.iter().enumerate() {
            let b = poly[(j + 1) % poly.len()];
            // Half-open in y, so a vertex on a row's centre line counts once
            let (low, high) = (a.1.min(b.1), a.1.max(b.1));
            let first = (low - 0.5).ceil().clamp(0.0, h as f32) as usize;
            let past = (high - 0.5).ceil().clamp(0.0, h as f32) as usize;
            if first < past {
                edges.push(MaskEdge { first, past, at: a, dx_dy: (b.0 - a.0) / (b.1 - a.1), bit: i });
            }
        }
    }
    edges.sort_unstable_by_key(|e| e.first);
    let (mut next, mut active, mut crossings) = (0, Vec::<usize>::new(), Vec::<(f32, T)>::new());
    for row in edges.first().map_or(0, |e| e.first)..rows {
        while next < edges.len() && edges[next].first == row {
            active.push(next);
            next += 1;
        }
        active.retain(|&k| edges[k].past > row);
        if active.is_empty() {
            if next == edges.len() {
                break;
            }
            continue;
        }
        let y = row as f32 + 0.5;
        crossings.clear();
        crossings.extend(active.iter().map(|&k| {
            let e = &edges[k];
            (fma(y - e.at.1, e.dx_dy, e.at.0), T::bit(e.bit))
        }));
        crossings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let line = &mut mask[row * cols..(row + 1) * cols];
        let mut inside = T::default();
        for pair in crossings.windows(2) {
            inside ^= pair[0].1;
            if inside == T::default() {
                continue;
            }
            // Texels whose centre lies in [left, right)
            let start = (pair[0].0 - 0.5).ceil().clamp(0.0, w as f32) as usize;
            let end = (pair[1].0 - 0.5).ceil().clamp(0.0, w as f32) as usize;
            line[start..end.max(start)].fill(inside);
        }
    }
    mask
}

/// How far up every occluder that cuts ALL bars reaches, per x bucket, as a
/// height above the bottom. Zero where none does
///
/// Only skylines count: they are closed down to the bottom edge, so below the
/// lowest point of their outline is inside them. And only those in `common`,
/// the bits every bar tests: a path cut by fewer is not hidden there. Within a
/// bucket the highest floor wins, since each hides everything under its own
#[must_use]
pub fn occluder_floor(occluders: &[Occluder], common: u16, fit: Fit) -> Vec<f32> {
    let (mut floor, mut own) = (Vec::new(), Vec::new());
    occluder_floor_into(&mut floor, &mut own, occluders, common, fit);
    floor
}

/// `occluder_floor` into buffers kept between placements: `floor` gets the
/// answer, `own` is scratch for one outline at a time
pub fn occluder_floor_into(floor: &mut Vec<f32>, own: &mut Vec<f32>, occluders: &[Occluder], common: u16, fit: Fit) {
    floor.clear();
    floor.resize(HORIZON_BUCKETS, 0.0);
    own.clear();
    own.resize(HORIZON_BUCKETS, f32::NAN);
    let last = (HORIZON_BUCKETS - 1) as f32;
    for (i, o) in occluders.iter().enumerate().take(16) {
        if o.closed || common & (1 << i) == 0 {
            continue;
        }
        // This outline's floor per bucket, then its union with the others. A
        // bucket it never spans hides nothing for it
        own.fill(f32::NAN);
        let pts = o.points.iter().map(|c| {
            let m = fit.map([c.x, c.y]);
            (m[0].clamp(0.0, 1.0), 1.0 - m[1].clamp(0.0, 1.0))
        });
        let pts: Vec<(f32, f32)> = pts.collect();
        // Only between its own ends, where it closes down to the bottom edge:
        // a stretch hooking back past an end hides nothing below it. Joins
        // round outward, so no bucket between segments is missed; the ends
        // round inward
        let (Some(first), Some(end)) = (pts.first(), pts.last()) else { continue };
        let (x0, x1) = (first.0.min(end.0), first.0.max(end.0));
        let (first, end) = (((x0 * last).ceil() as usize).min(HORIZON_BUCKETS - 1), (x1 * last).floor() as usize);
        for w in pts.windows(2) {
            let (a, b) = (w[0], w[1]);
            let lo = ((a.0.min(b.0) * last).floor() as usize).max(first);
            let hi = ((a.0.max(b.0) * last).ceil() as usize).min(end).min(HORIZON_BUCKETS - 1);
            let low = a.1.min(b.1);
            for slot in own.get_mut(lo..=hi).into_iter().flatten() {
                *slot = if slot.is_nan() { low } else { slot.min(low) };
            }
        }
        for (f, o) in floor.iter_mut().zip(own.iter()) {
            if !o.is_nan() {
                *f = f.max(*o);
            }
        }
    }
}

/// Split `count` bars between paths: exactly what `fixed` names, and the rest
/// between the paths that name nothing, in proportion to length
///
/// The total is always exactly `count`: the instance count, the SSBO and
/// cava's channel count have to agree. Named counts that cannot add up to it -
/// more than exists, or less with no path left to take the rest - are scaled
/// to it in proportion instead. A path too short to earn a bar gets none
/// rather than taking one from a long path
#[must_use]
pub fn allocate(lengths: &[f32], fixed: &[Option<u32>], count: u32) -> Vec<u32> {
    debug_assert_eq!(lengths.len(), fixed.len());
    let asked = fixed.iter().flatten().fold(0u32, |a, &n| a.saturating_add(n));
    let shared: Vec<usize> = fixed.iter().enumerate().filter(|(_, f)| f.is_none()).map(|(i, _)| i).collect();
    if asked > count || (asked < count && shared.is_empty()) {
        let weights: Vec<f32> = fixed.iter().map(|f| f.unwrap_or(0) as f32).collect();
        return split(&weights, count);
    }
    let mut out: Vec<u32> = fixed.iter().map(|f| f.unwrap_or(0)).collect();
    let weights: Vec<f32> = shared.iter().map(|&i| lengths[i]).collect();
    for (&i, n) in shared.iter().zip(split(&weights, count - asked)) {
        out[i] = n;
    }
    out
}

/// `count` in proportion to `weights`, largest remainder, so the parts add up
/// to exactly `count`
fn split(weights: &[f32], count: u32) -> Vec<u32> {
    let n = weights.len();
    if n == 0 {
        return Vec::new();
    }
    // In f64, where every u32 count is exact and the floored parts cannot
    // add up past `count`
    let total: f64 = weights.iter().copied().map(f64::from).sum();
    // NaN included: a weight that is not a positive number cannot be
    // proportioned by
    if !total.is_finite() || total <= 0.0 {
        // Spread evenly and let the remainder fall to the front, which at
        // least keeps the total right
        let each = count / n as u32;
        let mut out = vec![each; n];
        for slot in out.iter_mut().take((count % n as u32) as usize) {
            *slot += 1;
        }
        return out;
    }
    let ideal: Vec<f64> = weights.iter().map(|&w| f64::from(count) * f64::from(w) / total).collect();
    let mut out: Vec<u32> = ideal.iter().map(|v| *v as u32).collect();
    let assigned: u32 = out.iter().sum();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        (ideal[b] - ideal[b].floor())
            .total_cmp(&(ideal[a] - ideal[a].floor()))
            .then(a.cmp(&b))
    });
    for &i in order.iter().cycle().take(count.saturating_sub(assigned) as usize) {
        out[i] += 1;
    }
    out
}

/// Every bar of every path, in one buffer and so one draw
///
/// The shader indexes per instance and has no idea paths exist, so a second
/// curve costs only its own bars. Each bar carries its path's occluder mask
#[must_use]
pub fn build(paths: &[PathSpec], count: u32, aspect: f32, fit: Fit) -> Vec<Bar> {
    let mut out = Vec::new();
    build_into(&mut out, paths, count, aspect, fit);
    out
}

/// `build` into a buffer kept between placements: a move to another output
/// refills the same allocation instead of growing a new one
pub fn build_into(out: &mut Vec<Bar>, paths: &[PathSpec], count: u32, aspect: f32, fit: Fit) {
    out.clear();
    let usable: Vec<&PathSpec> = paths.iter().filter(|p| p.controls.len() >= 2).collect();
    if usable.is_empty() {
        return;
    }
    // Densified once and kept: measuring a path and sampling it are the same
    // walk, and build runs on every placement
    let arcs: Vec<Arc> = usable
        .iter()
        .map(|p| {
            let mapped: Vec<Control> = p
                .controls
                .iter()
                .map(|c| {
                    let m = fit.map([c.x, c.y]);
                    Control { x: m[0], y: m[1], ..*c }
                })
                .collect();
            arc(&mapped, aspect)
        })
        .collect();
    let counts = allocate(
        &arcs.iter().map(|a| a.total).collect::<Vec<_>>(),
        &usable.iter().map(|p| p.bars).collect::<Vec<_>>(),
        count,
    );
    out.reserve(count as usize);
    for ((spec, a), n) in usable.iter().zip(&arcs).zip(counts) {
        // With a gap, a bar is its share of the path less that much of
        // itself; the arc is measured in NDC heights, a width in NDC widths
        let width = spec.gap.map_or(spec.width, |g| a.total / n.max(1) as f32 / aspect / (1.0 + g));
        let bars = sample_arc(a, n as usize, spec.flip, spec.upright, aspect);
        out.extend(bars.into_iter().map(|(s, scale)| Bar {
            pos: s.pos,
            normal: s.normal,
            reach: spec.reach * scale,
            width: width * scale,
            mask: spec.mask,
            palette: spec.palette,
        }));
    }
}

/// Each bar's palette as the curve shader reads it: the palette's first stop,
/// its stop count less one, then where the bar starts along the bars sharing
/// that palette and how far one bar runs, both 0..1. Sharing it, a palette
/// runs along those bars in order, as the one palette runs along every bar
#[must_use]
pub fn bar_palettes(bars: &[Bar], slots: &[PaletteSlot]) -> Vec<[f32; 4]> {
    if slots.is_empty() {
        return Vec::new();
    }
    let at = |b: &Bar| Some(usize::from(b.palette)).filter(|&p| p < slots.len()).unwrap_or(0);
    let mut total = vec![0u32; slots.len()];
    for b in bars {
        total[at(b)] += 1;
    }
    let mut seen = vec![0u32; slots.len()];
    bars.iter()
        .map(|b| {
            let p = at(b);
            let (slot, n) = (slots[p], total[p] as f32);
            let k = seen[p] as f32;
            seen[p] += 1;
            [slot.first as f32, (slot.stops - 1) as f32, k / n, 1.0 / n]
        })
        .collect()
}

/// A full-volume bar's four corners in the output's NDC, placed exactly as the
/// curve vertex shader places them: base left, base right, tip left, tip right
///
/// `aspect` is the output's width / height. The normal is unit length in
/// pixels and NDC stretches x by the aspect, so both vectors are mapped back
/// before they are scaled
#[must_use]
pub fn corners(bar: &Bar, aspect: f32) -> [[f32; 2]; 4] {
    let n = bar.normal;
    let across = [-n[1] * bar.width, n[0] * aspect * bar.width];
    let along = [n[0] / aspect * bar.reach, n[1] * bar.reach];
    // The vertex shader's own form, so the CPU box matches what it draws
    [(-0.5, 0.0), (0.5, 0.0), (-0.5, 1.0), (0.5, 1.0)].map(|(u, v)| {
        [
            fma(along[0], v, fma(across[0], u, bar.pos[0])),
            fma(along[1], v, fma(across[1], u, bar.pos[1])),
        ]
    })
}

/// NDC bounding box of every bar at full volume: `(min_x, min_y, max_x,
/// max_y)`.
///
/// The hull of both ends of every bar, not of the path: a leaning bar reaches
/// outside the path's own box. Lets the surface shrink to the curve
#[must_use]
pub fn bounds(bars: &[Bar], aspect: f32, mirror: bool) -> (f32, f32, f32, f32) {
    let (mut x0, mut y0) = (f32::MAX, f32::MAX);
    let (mut x1, mut y1) = (f32::MIN, f32::MIN);
    // Mirrored, a bar also reaches its own length back behind the path: its
    // tip corners reflected through its base
    let reflected = |b: &Bar| {
        let c = corners(b, aspect);
        [0, 1].map(|i| [fma(2.0, c[i][0], -c[i + 2][0]), fma(2.0, c[i][1], -c[i + 2][1])])
    };
    let back = bars.iter().filter(|_| mirror).flat_map(reflected);
    for [x, y] in bars.iter().flat_map(|b| corners(b, aspect)).chain(back) {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    if x0 > x1 { (-1.0, -1.0, 1.0, 1.0) } else { (x0, y0, x1, y1) }
}

/// Resolution of the sampled occluder floor
///
/// 2048 is about one output pixel per bucket at 1920, fine enough to follow a
/// steep stretch of outline when the surface is sized to it
pub const HORIZON_BUCKETS: usize = 2048;

/// FNV-1a over a file's bytes, hex
///
/// Content, not path: this wallpaper collection gets renamed and moved between
/// folders, and a filename key breaks on every one of those while a content key
/// survives them. Not cryptographic and does not need to be - it distinguishes
/// a few hundred images
///
/// Hand-rolled rather than `DefaultHasher`, whose output std explicitly does
/// not promise to be stable across releases: a toolchain bump would silently
/// invalidate every key in the config
///
/// Read a block at a time: a video wallpaper runs to tens of megabytes
#[must_use]
pub fn content_key(path: &std::path::Path) -> Option<String> {
    key_from(&mut std::fs::File::open(path).ok()?, FNV_START)
}

/// FNV-1a carried on from `h` over the rest of the file, hex
fn key_from(file: &mut std::fs::File, mut h: u64) -> Option<String> {
    use std::io::Read as _;
    let mut block = vec![0u8; 1 << 16];
    loop {
        match file.read(&mut block) {
            Ok(0) => return Some(format!("{h:016x}")),
            Ok(n) => h = fnv1a_from(h, &block[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// A wallpaper's key and its `wallpaper_size`, from one open of the file
#[must_use]
pub fn describe(path: &std::path::Path) -> Option<(String, Option<(u32, u32)>)> {
    let mut file = std::fs::File::open(path).ok()?;
    let head = read_head(&mut file)?;
    let key = key_from(&mut file, fnv1a_from(FNV_START, &head))?;
    Some((key, head_size(&head, file).or_else(|| crate::wallpaper::video::size(path))))
}

/// A wallpaper's pixel size: an image's from its header, anything else's,
/// a video above all, from ffprobe. None is taken as output-shaped
#[must_use]
pub fn wallpaper_size(path: &std::path::Path) -> Option<(u32, u32)> {
    image_size(path).or_else(|| crate::wallpaper::video::size(path))
}

/// An image's pixel dimensions, read from the file's header
///
/// Header only: the size is needed to work out how the image is cropped onto
/// the output, and decoding a 3-megapixel JPEG to learn two integers would be
/// absurd. PNG, JPEG, WebP and GIF cover what wallpaper daemons are fed
///
/// Reads the first 64 KiB. A JPEG whose metadata pushes its frame header
/// further in is walked segment by segment, the metadata seeked past
#[must_use]
pub fn image_size(path: &std::path::Path) -> Option<(u32, u32)> {
    let mut file = std::fs::File::open(path).ok()?;
    let head = read_head(&mut file)?;
    head_size(&head, file)
}

/// How much of a file the size is looked for in
const IMAGE_HEAD: usize = 64 << 10;

/// The first `IMAGE_HEAD` bytes, or all of a shorter file
fn read_head(file: &mut std::fs::File) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut head = Vec::with_capacity(IMAGE_HEAD);
    file.by_ref().take(IMAGE_HEAD as u64).read_to_end(&mut head).ok()?;
    Some(head)
}

/// The size in an image's head, or further into a JPEG whose metadata pushes
/// its frame header past it
fn head_size(head: &[u8], file: std::fs::File) -> Option<(u32, u32)> {
    if let Some(size) = size_of_image(head) {
        return Some(size);
    }
    if head.len() < IMAGE_HEAD || !head.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    jpeg_size(std::io::BufReader::new(file))
}

/// A JPEG's size from its frame header, walking the marker segments before
/// it: a marker is 0xFF, any further 0xFF fill, then its type. None once the
/// scan or the image's end comes first, or for a size the header leaves to a
/// later marker
fn jpeg_size(mut r: impl std::io::Read + std::io::Seek) -> Option<(u32, u32)> {
    let mut byte = [0u8; 1];
    let mut next = |r: &mut dyn std::io::Read| r.read_exact(&mut byte).ok().map(|()| byte[0]);
    r.seek(std::io::SeekFrom::Start(2)).ok()?;
    loop {
        if next(&mut r)? != 0xff {
            continue;
        }
        let marker = loop {
            let b = next(&mut r)?;
            if b != 0xff {
                break b;
            }
        };
        match marker {
            // Stuffing, the standalone RSTn and TEM, or SOI again
            0x00 | 0x01 | 0xd0..=0xd8 => continue,
            // EOI, or SOS: compressed data from here, and a frame header comes before it
            0xd9 | 0xda => return None,
            _ => {}
        }
        let mut len = [0u8; 2];
        r.read_exact(&mut len).ok()?;
        let len = u16::from_be_bytes(len);
        if len < 2 {
            return None;
        }
        // Any SOFn except the four that are not frame headers
        if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            let mut head = [0u8; 5];
            if len < 8 || r.read_exact(&mut head).is_err() {
                return None;
            }
            let (h, w) = (u16::from_be_bytes([head[1], head[2]]), u16::from_be_bytes([head[3], head[4]]));
            return (w > 0 && h > 0).then_some((u32::from(w), u32::from(h)));
        }
        r.seek(std::io::SeekFrom::Current(i64::from(len) - 2)).ok()?;
    }
}

/// As `image_size`, for bytes already in hand
#[must_use]
pub fn size_of_image(b: &[u8]) -> Option<(u32, u32)> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") && b.len() >= 24 {
        // IHDR is always the first chunk: width and height as big-endian u32
        let n = |at: usize| u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        return Some((n(16), n(20)));
    }
    // GIF: the logical screen, little-endian u16s after the signature
    if (b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")) && b.len() >= 10 {
        let n = |at: usize| u32::from(u16::from_le_bytes([b[at], b[at + 1]]));
        return Some((n(6), n(8)));
    }
    // WebP: RIFF container, canvas size in the first chunk
    if b.len() >= 30 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        let le16 = |at: usize| u32::from(u16::from_le_bytes([b[at], b[at + 1]]));
        let le24 = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], 0]);
        return match &b[12..16] {
            // Lossless: signature byte, then 14-bit width-1 and height-1
            b"VP8L" if b[20] == 0x2f => {
                let bits = u32::from_le_bytes([b[21], b[22], b[23], b[24]]);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            // Extended: flags and reserved, then 24-bit canvas less one
            b"VP8X" => Some((le24(24) + 1, le24(27) + 1)),
            // Lossy: frame tag and sync code, then 14-bit width and height
            b"VP8 " if b[23..26] == [0x9d, 0x01, 0x2a] => {
                Some((le16(26) & 0x3fff, le16(28) & 0x3fff))
            }
            _ => None,
        };
    }

    if !b.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    jpeg_size(std::io::Cursor::new(b))
}

/// How a wallpaper's coordinates land on the output
///
/// A curve is drawn on the IMAGE, but the image is not what the output shows:
/// a wallpaper daemon covers the screen with it, scaling to the larger of the
/// two ratios and cropping the overflow. Same aspect, and the two agree and
/// this is the identity; different aspect, and a point that sits on a ridge in
/// the file sits somewhere else entirely on the screen
///
/// The map is a uniform scale plus a translation, so it moves bars without
/// skewing them: an angle on the image is the same angle on the output
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fit {
    pub sx: f32,
    pub sy: f32,
    pub ox: f32,
    pub oy: f32,
}

impl Default for Fit {
    fn default() -> Self {
        Self::STRETCH
    }
}

impl Fit {
    /// The image is treated as already output-shaped. What every curve
    /// authored before `image_size` existed assumed, and what a daemon that
    /// stretches rather than crops actually does
    pub const STRETCH: Self = Self { sx: 1.0, sy: 1.0, ox: 0.0, oy: 0.0 };

    /// Scale to cover the output, centre, crop the overflow
    #[must_use]
    pub fn cover(image: (u32, u32), output: (u32, u32)) -> Self {
        let (iw, ih) = (image.0 as f32, image.1 as f32);
        let (ow, oh) = (output.0 as f32, output.1 as f32);
        if iw <= 0.0 || ih <= 0.0 || ow <= 0.0 || oh <= 0.0 {
            return Self::STRETCH;
        }
        let scale = (ow / iw).max(oh / ih);
        let (sx, sy) = (iw * scale / ow, ih * scale / oh);
        Self { sx, sy, ox: (1.0 - sx) * 0.5, oy: (1.0 - sy) * 0.5 }
    }

    /// Image coordinates to output coordinates, both normalised, origin top
    /// left
    #[must_use]
    pub const fn map(&self, p: [f32; 2]) -> [f32; 2] {
        [fma(p[0], self.sx, self.ox), fma(p[1], self.sy, self.oy)]
    }
}

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64 carried on from `h`, so a file hashes a block at a time. Split
/// out so a known-answer test can reach it: the prime is 11 hex digits and a
/// twelfth typo'd zero still produces plausible-looking hashes that simply
/// never match the ones anything else computes
fn fnv1a_from(mut h: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// The wallpaper the shell currently has set, if it says
#[must_use]
pub fn current_wallpaper() -> Option<std::path::PathBuf> {
    crate::wallpaper::current()
}

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::suboptimal_flops, clippy::manual_midpoint, clippy::decimal_bitwise_operands, reason = "tests compare exact values and keep their maths independent of the code they check")]
mod tests {
    use super::*;

    fn line(n: usize) -> Vec<Control> {
        (0..n)
            .map(|i| Control { x: i as f32 / (n - 1) as f32, y: 0.5, scale: 1.0, angle: None, tension: 0.0 })
            .collect()
    }

    /// A horizontal line must come back as bars pointing straight up, evenly
    /// spaced - i.e. curve mode with a flat path reproduces the bars mode it
    /// generalises
    #[test]
    fn a_flat_path_reproduces_a_row_of_bars() {
        let s = resample(&line(4), 8, false, false, 1.0);
        assert_eq!(s.len(), 8);
        for (sample, scale) in &s {
            assert!((sample.pos[1] - 0.0).abs() < 1e-3, "y drifted: {:?}", sample.pos);
            assert!((sample.normal[0]).abs() < 1e-3, "normal not vertical");
            assert!((sample.normal[1] - 1.0).abs() < 1e-3, "normal not up");
            assert!((scale - 1.0).abs() < 1e-6);
        }
        // Evenly spaced along x
        let gaps: Vec<f32> = s.windows(2).map(|w| w[1].0.pos[0] - w[0].0.pos[0]).collect();
        let first = gaps[0];
        for g in &gaps {
            assert!((g - first).abs() < 1e-3, "uneven spacing: {gaps:?}");
        }
    }

    /// Normals stay unit length whatever the path does; a non-unit normal
    /// scales the bar with the slope and the visualiser gets taller on hills
    #[test]
    fn normals_are_unit_length_on_a_slope() {
        let controls = vec![
            Control { x: 0.0, y: 0.9, scale: 1.0, angle: None, tension: 0.0 },
            Control { x: 0.35, y: 0.3, scale: 1.0, angle: None, tension: 0.0 },
            Control { x: 0.7, y: 0.6, scale: 1.0, angle: None, tension: 0.0 },
            Control { x: 1.0, y: 0.35, scale: 1.0, angle: None, tension: 0.0 },
        ];
        for (s, _) in resample(&controls, 32, false, false, 1.0) {
            let len = (s.normal[0].powi(2) + s.normal[1].powi(2)).sqrt();
            assert!((len - 1.0).abs() < 1e-3, "normal length {len}");
        }
    }

    /// flip mirrors the normal and nothing else
    #[test]
    fn flip_only_reverses_the_normal() {
        let c = line(3);
        for ((a, _), (b, _)) in resample(&c, 6, false, false, 1.0).iter().zip(resample(&c, 6, true, false, 1.0).iter()) {
            assert_eq!(a.pos, b.pos);
            assert!((a.normal[0] + b.normal[0]).abs() < 1e-6);
            assert!((a.normal[1] + b.normal[1]).abs() < 1e-6);
        }
    }

    /// Per-point scale interpolates along the path - this is what makes a
    /// distant stretch of ridge carry shorter bars
    #[test]
    fn scale_interpolates_between_control_points() {
        let controls = vec![
            Control { x: 0.0, y: 0.5, scale: 1.0, angle: None, tension: 0.0 },
            Control { x: 1.0, y: 0.5, scale: 0.2, angle: None, tension: 0.0 },
        ];
        let s = resample(&controls, 10, false, false, 1.0);
        assert!(s[0].1 > s[9].1, "scale should fall along the path");
        assert!(s[0].1 <= 1.0 && s[9].1 >= 0.2);
        // Monotone, not jumping about
        for w in s.windows(2) {
            assert!(w[1].1 <= w[0].1 + 1e-6, "scale not monotone");
        }
    }

    /// Known answers from the FNV reference vectors. Without these a typo in
    /// the prime is invisible: every key still looks like a hash, and the only
    /// symptom is that no curve ever matches its wallpaper
    #[test]
    fn fnv1a_matches_the_reference_vectors() {
        assert_eq!(fnv1a_from(FNV_START, b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_from(FNV_START, b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_from(FNV_START, b"foobar"), 0x8594_4171_f739_67e8);
        assert_eq!(fnv1a_from(fnv1a_from(FNV_START, b"foo"), b"bar"), 0x8594_4171_f739_67e8, "carried on");
    }

    /// The key read a block at a time is the hash of the whole file, so every
    /// key already written still matches its wallpaper
    #[test]
    fn a_file_key_hashes_the_whole_file_in_blocks() {
        let path = std::env::temp_dir().join(format!("cavawall-key-{}", std::process::id()));
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(content_key(&path), Some(format!("{:016x}", fnv1a_from(FNV_START, &bytes))));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_gif_reads_its_size() {
        assert_eq!(size_of_image(b"GIF89a\x80\x07\x38\x04\xf7\x00\x00"), Some((1920, 1080)));
    }

    /// A JPEG: SOI, the segments given, then whatever follows
    fn jpeg(segments: &[(u8, &[u8])], tail: &[u8]) -> Vec<u8> {
        let mut b = vec![0xff, 0xd8];
        for (marker, body) in segments {
            b.extend([0xff, *marker]);
            b.extend(u16::try_from(body.len() + 2).unwrap().to_be_bytes());
            b.extend(*body);
        }
        b.extend(tail);
        b
    }

    /// Precision, then height and width, then the components
    const SOF_1080P: &[u8] = &[8, 0x04, 0x38, 0x07, 0x80, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1];

    #[test]
    fn a_jpeg_reads_its_size_from_the_frame_header() {
        assert_eq!(size_of_image(&jpeg(&[(0xe0, b"JFIF\0\x01\x01"), (0xc0, SOF_1080P)], &[])), Some((1920, 1080)));
        let mut padded = jpeg(&[(0xe0, b"JFIF\0")], &[0xff, 0xff, 0xff]);
        padded.extend(&jpeg(&[(0xc2, SOF_1080P)], &[])[2..]);
        assert_eq!(size_of_image(&padded), Some((1920, 1080)), "fill bytes before a progressive frame header");
    }

    #[test]
    fn a_jpeg_without_a_frame_header_before_its_scan_has_no_size() {
        // A fake frame header inside the compressed data must not be read
        let scan = jpeg(&[(0xda, &[1, 1, 0, 0, 63, 0])], &[0xff, 0xc0, 0x00, 0x11, 8, 0x04, 0x38, 0x07, 0x80]);
        assert_eq!(size_of_image(&scan), None);
        let deferred = [8, 0, 0, 0x07, 0x80, 1, 1, 0x11, 0];
        assert_eq!(size_of_image(&jpeg(&[(0xc0, &deferred)], &[])), None, "a height left to a DNL marker");
        assert_eq!(size_of_image(&jpeg(&[(0xc0, &[8, 0x04])], &[])), None, "a header too short to hold the size");
    }

    /// Metadata past the first 64 KiB is seeked over, not read
    #[test]
    fn a_jpeg_with_big_metadata_still_reads_its_size() {
        let exif = vec![0u8; 65_000];
        let b = jpeg(&[(0xe1, &exif), (0xe2, &exif), (0xc0, SOF_1080P)], &[0u8; 64]);
        let path = std::env::temp_dir().join(format!("cavawall-jpeg-{}", std::process::id()));
        std::fs::write(&path, &b).unwrap();
        assert_eq!(image_size(&path), Some((1920, 1080)));
        std::fs::remove_file(&path).unwrap();
    }

    /// One open gives the same key and size as reading for each
    #[test]
    fn describe_reads_the_key_and_the_size_in_one_open() {
        let exif = vec![0u8; 65_000];
        let b = jpeg(&[(0xe1, &exif), (0xe2, &exif), (0xc0, SOF_1080P)], &[0u8; 64]);
        let path = std::env::temp_dir().join(format!("cavawall-describe-{}", std::process::id()));
        std::fs::write(&path, &b).unwrap();
        assert_eq!(describe(&path), Some((content_key(&path).unwrap(), Some((1920, 1080)))));
        std::fs::remove_file(&path).unwrap();
    }

    /// A per-point angle overrides the tangent, and only where it is set
    #[test]
    fn angle_override_beats_the_tangent() {
        let controls = vec![
            Control { x: 0.0, y: 0.9, scale: 1.0, angle: Some(90.0), tension: 0.0 },
            Control { x: 1.0, y: 0.2, scale: 1.0, angle: Some(90.0), tension: 0.0 },
        ];
        for (s, _) in resample(&controls, 8, false, false, 1.0) {
            // 90 degrees clockwise from up is straight right
            assert!((s.normal[0] - 1.0).abs() < 1e-3, "normal {:?}", s.normal);
            assert!(s.normal[1].abs() < 1e-3);
        }
        // Without it the same slope leans
        let plain = vec![
            Control { x: 0.0, y: 0.9, scale: 1.0, angle: None, tension: 0.0 },
            Control { x: 1.0, y: 0.2, scale: 1.0, angle: None, tension: 0.0 },
        ];
        assert!(resample(&plain, 8, false, false, 1.0).iter().all(|(s, _)| s.normal[0] < 0.95));
    }

    /// Clockwise from up, as an override is written
    fn degrees(s: &Sample) -> f32 {
        s.normal[0].atan2(s.normal[1]).to_degrees()
    }

    /// Many bars on a three-point arch turn by a little more or less each,
    /// never several the same way and then a jump, as bars on one chord did
    #[test]
    fn normals_turn_with_the_spline_not_in_steps() {
        let arch = [Control::at(0.1, 0.6), Control::at(0.5, 0.3), Control::at(0.9, 0.6)];
        let angles: Vec<f32> = resample(&arch, 100, false, false, 16.0 / 9.0).iter().map(|(s, _)| degrees(s)).collect();
        assert!(angles[99] - angles[0] > 40.0, "the arch turns its bars: {} to {}", angles[0], angles[99]);
        let turns: Vec<f32> = angles.windows(2).map(|w| w[1] - w[0]).collect();
        let kink = turns.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        assert!(kink < 1.5, "a bar turns {kink} degrees more than the one before it");
    }

    /// An angle on one end of a stretch fades into the path's own normal by
    /// the other end, rather than holding to it and snapping back there
    #[test]
    fn a_one_sided_angle_fades_into_the_path() {
        let flat = [Control { angle: Some(90.0), ..Control::at(0.0, 0.5) }, Control::at(0.5, 0.5), Control::at(1.0, 0.5)];
        let angles: Vec<f32> = resample(&flat, 64, false, false, 1.0).iter().map(|(s, _)| degrees(s)).collect();
        assert!(angles[0] > 80.0, "the first bar takes the override: {}", angles[0]);
        assert!(angles[32..].iter().all(|a| a.abs() < 1e-3), "past the next point, the path's own: {:?}", &angles[32..]);
        let jump = angles.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        assert!(jump < 10.0, "no bar turns {jump} degrees from the last");
    }

    /// A gap sizes the bars from how far apart they sit, a fraction of a bar
    /// between each, as `[bars] gap` does along a row
    #[test]
    fn a_gap_sizes_bars_from_their_spacing() {
        let across = PathSpec {
            controls: Box::new([Control::at(0.0, 0.5), Control::at(1.0, 0.5)]),
            width: 0.01,
            gap: Some(0.5),
            ..PathSpec::default()
        };
        // Ten slots across the full width, 2.0 of NDC: each bar is a slot
        // less half a bar
        for b in build(std::slice::from_ref(&across), 10, 16.0 / 9.0, Fit::STRETCH) {
            assert!((b.width - 2.0 / 10.0 / 1.5).abs() < 1e-4, "width {}", b.width);
        }
        let set = PathSpec { gap: None, ..across };
        assert!(build(&[set], 10, 16.0 / 9.0, Fit::STRETCH).iter().all(|b| (b.width - 0.01).abs() < 1e-6), "no gap, the width as set");
    }

    /// A bar standing straight up from the middle of the screen occupies the
    /// upper half and nothing else - that is the whole point of shrinking the
    /// surface to it
    #[test]
    fn bounds_cover_bar_and_width() {
        let bar = Bar { pos: [0.0, 0.0], normal: [0.0, 1.0], reach: 0.5, width: 0.2, mask: 0, palette: 0 };
        let (x0, y0, x1, y1) = bounds(&[bar], 16.0 / 9.0, false);
        assert!((x0 - -0.1).abs() < 1e-6 && (x1 - 0.1).abs() < 1e-6, "width straddles the base");
        assert!((y0 - 0.0).abs() < 1e-6 && (y1 - 0.5).abs() < 1e-6, "reach sets the top");
        assert_eq!(bounds(&[], 1.0, false), (-1.0, -1.0, 1.0, 1.0), "no bars claims everything");
        // Mirrored, it reaches as far below its base as above
        let (_, y0, _, y1) = bounds(&[bar], 16.0 / 9.0, true);
        assert!((y0 - -0.5).abs() < 1e-6 && (y1 - 0.5).abs() < 1e-6, "{y0} {y1}");
    }

    /// A leaning bar has to stay a rectangle ON SCREEN, at the angle its normal
    /// gives: the corners, taken to pixels, are perpendicular and the right
    /// size. NDC is not square, so using the pixel-frame normal there directly
    /// tilts the bar further and shears it into a parallelogram
    #[test]
    fn a_leaning_bar_is_a_rectangle_on_a_wide_output() {
        let (ow, oh) = (1920.0f32, 1080.0f32);
        let r = 30f32.to_radians();
        let bar = Bar { pos: [0.1, -0.2], normal: [r.sin(), r.cos()], reach: 0.4, width: 0.02, mask: 0, palette: 0 };
        let px = |p: [f32; 2]| [(p[0] + 1.0) * 0.5 * ow, (p[1] + 1.0) * 0.5 * oh];
        let c = corners(&bar, ow / oh).map(px);
        let across = [c[1][0] - c[0][0], c[1][1] - c[0][1]];
        let along = [c[2][0] - c[0][0], c[2][1] - c[0][1]];
        let dot = across[0] * along[0] + across[1] * along[1];
        let (la, lb) = (across[0].hypot(across[1]), along[0].hypot(along[1]));
        assert!(dot.abs() / (la * lb) < 1e-4, "sheared: cos = {}", dot / (la * lb));
        // Reach is a fraction of output height and width of output width,
        // whichever way the bar points
        assert!((lb - 0.4 * 0.5 * oh).abs() < 0.05, "reach {lb}");
        assert!((la - 0.02 * 0.5 * ow).abs() < 0.05, "width {la}");
        // And it leans at the normal's own angle, 30 degrees from vertical
        assert!((along[0].atan2(along[1]).to_degrees() - 30.0).abs() < 0.01);
    }

    /// The instance count, the SSBO and cava's channels all have to agree, so
    /// an allocation that is one off is a desync, not a rounding detail
    #[test]
    fn allocation_is_proportional_and_exact() {
        let free = |n| vec![None; n];
        assert_eq!(allocate(&[3.0, 1.0], &free(2), 40), vec![30, 10]);
        // 10 bars over thirds: 3.33 each, and the remainder goes to the
        // largest fraction first
        let split = allocate(&[1.0, 1.0, 1.0], &free(3), 10);
        assert_eq!(split.iter().sum::<u32>(), 10);
        assert_eq!(split, vec![4, 3, 3]);
        // A path too short to earn a bar gets none rather than stealing one
        assert_eq!(allocate(&[100.0, 0.001], &free(2), 8), vec![8, 0]);
        // Degenerate input still totals exactly
        assert_eq!(allocate(&[0.0, 0.0], &free(2), 5).iter().sum::<u32>(), 5);
        assert_eq!(allocate(&[], &free(0), 5), Vec::<u32>::new());
        for n in [1u32, 7, 27, 64, 200] {
            assert_eq!(allocate(&[2.0, 5.0, 0.3], &free(3), n).iter().sum::<u32>(), n, "for {n}");
        }
    }

    /// A path that names a count gets it; the others share what is left, and
    /// the total still lands exactly on what cava produces
    #[test]
    fn a_fixed_count_is_taken_off_the_top() {
        assert_eq!(allocate(&[1.0, 1.0], &[Some(6), None], 20), vec![6, 14]);
        // Length still decides between the paths that did not name one
        assert_eq!(allocate(&[1.0, 3.0, 1.0], &[Some(10), None, None], 30), vec![10, 15, 5]);
        // Asking for more than exists shares out what exists, in proportion
        // to what was asked - nobody gets their number, and the total holds
        let over = allocate(&[1.0, 1.0], &[Some(30), Some(10)], 20);
        assert_eq!(over, vec![15, 5]);
        assert_eq!(over.iter().sum::<u32>(), 20);
        // Every bar named, exactly: no remainder to share
        assert_eq!(allocate(&[1.0, 1.0], &[Some(7), Some(13)], 20), vec![7, 13]);
        // Every bar named but short of the total, with no path left to take
        // the rest: scaled up, so no instance reads past the buffer
        let under = allocate(&[1.0, 1.0], &[Some(3), Some(10)], 26);
        assert_eq!(under, vec![6, 20]);
    }

    fn seg(x0: f32, x1: f32, y: f32) -> Box<[Control]> {
        vec![
            Control { x: x0, y, scale: 1.0, angle: None, tension: 0.0 },
            Control { x: x1, y, scale: 1.0, angle: None, tension: 0.0 },
        ]
        .into()
    }

    /// Two paths share one buffer, and each bar carries its own reach and its
    /// path's occluder mask - the shader has no idea paths exist
    #[test]
    fn build_splits_bars_and_keeps_per_path_reach() {
        let paths = vec![
            PathSpec { controls: seg(0.0, 0.6, 0.5), reach: 0.4, width: 0.01, mask: 0b01, ..Default::default() },
            PathSpec { controls: seg(0.7, 1.0, 0.5), reach: 0.1, width: 0.02, mask: 0b10, ..Default::default() },
        ];
        let bars = build(&paths, 20, 16.0 / 9.0, Fit::STRETCH);
        assert_eq!(bars.len(), 20);
        // Twice the length, twice the bars
        let long: Vec<&Bar> = bars.iter().filter(|b| (b.reach - 0.4).abs() < 1e-6).collect();
        assert_eq!(long.len(), 13, "0.6 against 0.3 of width");
        assert!(long.iter().all(|b| b.mask == 0b01), "a bar keeps its path's mask");
        assert!(bars.iter().filter(|b| b.mask == 0b10).all(|b| (b.reach - 0.1).abs() < 1e-6));
        // And its path's palette
        let mut own = paths.clone();
        own[1].palette = 1;
        let bars = build(&own, 20, 16.0 / 9.0, Fit::STRETCH);
        assert!(bars.iter().all(|b| b.palette == u16::from(b.mask == 0b10)));
        // A path with too few points to be a curve is skipped, not drawn as a
        // point: one path left means it takes every bar
        let broken = vec![paths[0].clone(), PathSpec::default()];
        assert_eq!(build(&broken, 9, 1.0, Fit::STRETCH).len(), 9);
        assert_eq!(build(&[], 9, 1.0, Fit::STRETCH), []);
    }

    /// A bar finds its palette's stops, and the bars sharing a palette run
    /// along it in order, each covering its share
    #[test]
    fn each_bar_knows_its_palette_and_its_place_along_it() {
        let bar = |palette| Bar { palette, ..Bar::default() };
        let slots = [PaletteSlot { first: 0, stops: 3 }, PaletteSlot { first: 4, stops: 2 }];
        let got = bar_palettes(&[bar(0), bar(1), bar(0), bar(1), bar(0), bar(7)], &slots);
        // Four bars in the first palette, an unknown index among them
        assert_eq!(got[0], [0.0, 2.0, 0.0, 0.25]);
        assert_eq!(got[2], [0.0, 2.0, 0.25, 0.25]);
        assert_eq!(got[5], [0.0, 2.0, 0.75, 0.25], "an index past the slots falls back to the first");
        assert_eq!(got[1], [4.0, 1.0, 0.0, 0.5]);
        assert_eq!(got[3], [4.0, 1.0, 0.5, 0.5]);
        assert_eq!(bar_palettes(&[bar(0)], &[]), Vec::<[f32; 4]>::new());
    }

    /// Parity fill by XOR needs every point inside a polygon covered an odd
    /// number of times: each texel takes its shape's bit where its centre
    /// is inside by parity
    #[test]
    fn occluders_fill_their_bits_by_parity() {
        let point = |x, y| Control { x, y, scale: 1.0, angle: None, tension: 0.0 };
        let ridge = Occluder { points: seg(0.1, 0.9, 0.5), closed: false };
        let rock = Occluder { points: vec![point(0.2, 0.2), point(0.4, 0.2), point(0.3, 0.4)].into(), closed: true };
        // Crosses itself: the two lobes fill, the crossing does not double up
        let bow = Occluder { points: vec![point(0.5, 0.1), point(0.9, 0.4), point(0.9, 0.1), point(0.5, 0.4)].into(), closed: true };
        // The skyline gains two bottom corners
        assert_eq!(ridge.polygon(Fit::STRETCH).len(), 4);
        let corner = ridge.polygon(Fit::STRETCH)[2];
        assert!((corner[0] - 0.8).abs() < 1e-6 && corner[1] == -1.0, "down to the bottom edge");
        assert_eq!(rock.polygon(Fit::STRETCH).len(), 3, "a closed shape gains nothing");
        let shapes = [ridge, rock, bow];
        // A surface that is part of the output: the box's own map
        for (size, map) in [((64, 48), ([1.0, 1.0], [0.0, 0.0])), ((50, 30), ([1.6, 2.5], [0.3, -0.4]))] {
            let mask = occluder_mask(&shapes, Fit::STRETCH, size, map);
            assert!(matches!(mask, Mask::Narrow(_)), "three shapes take a byte a texel");
            let (w, h) = (size.0 as f32, size.1 as f32);
            for (i, s) in shapes.iter().enumerate() {
                let poly: Vec<[f32; 2]> = s
                    .polygon(Fit::STRETCH)
                    .iter()
                    .map(|p| [(p[0] * map.0[0] + map.1[0] + 1.0) * w / 2.0, (p[1] * map.0[1] + map.1[1] + 1.0) * h / 2.0])
                    .collect();
                for t in 0..(size.0 * size.1) as usize {
                    let texel = mask.texel(t);
                    let (x, y) = ((t % size.0 as usize) as f32 + 0.5, (t / size.0 as usize) as f32 + 0.5);
                    let inside = (0..poly.len()).fold(false, |inside, j| {
                        let (a, b) = (poly[j], poly[(j + 1) % poly.len()]);
                        let crosses = (a[1] > y) != (b[1] > y) && x < (b[0] - a[0]) * (y - a[1]) / (b[1] - a[1]) + a[0];
                        inside ^ crosses
                    });
                    assert_eq!(texel & (1 << i) != 0, inside, "shape {i} at texel ({x}, {y}) of {size:?}");
                }
            }
        }
        let mask = occluder_mask(&shapes, Fit::STRETCH, (64, 48), ([1.0, 1.0], [0.0, 0.0]));
        assert_eq!(mask.texel(2 * 64 + 32) & 1, 1, "under the skyline, near the bottom row");
        assert_eq!(mask.texel(46 * 64 + 32), 0, "above everything, near the top");
        // Nine shapes take two bytes a texel, the ninth's bit included
        let nine: Vec<Occluder> = (0..9).map(|i| Occluder { points: vec![point(0.1 * i as f32, 0.2), point(0.1 * i as f32 + 0.08, 0.2), point(0.1 * i as f32 + 0.04, 0.4)].into(), closed: true }).collect();
        let wide = occluder_mask(&nine, Fit::STRETCH, (100, 40), ([1.0, 1.0], [0.0, 0.0]));
        assert!(matches!(wide, Mask::Wide(_)));
        assert_eq!(wide.bytes().len(), 100 * 40 * 2);
        assert_eq!(wide.texel(31 * 100 + 84), 1 << 8, "inside the ninth, near its foot");
    }

    /// The floor never claims a texel the mask leaves visible, an outline that
    /// hooks back past its own end included: below the hook nothing is hidden
    #[test]
    fn the_floor_stays_inside_the_mask() {
        let point = |x, y| Control { x, y, scale: 1.0, angle: None, tension: 0.0 };
        let hook = Occluder { points: vec![point(0.25, 0.5), point(0.10, 0.4), point(0.80, 0.5)].into(), closed: false };
        let ridge = Occluder { points: vec![point(0.0, 0.6), point(0.5, 0.4), point(1.0, 0.7)].into(), closed: false };
        let back = Occluder { points: vec![point(0.9, 0.55), point(0.3, 0.45), point(0.6, 0.65), point(0.2, 0.5)].into(), closed: false };
        let (w, h) = (200u32, 120u32);
        for shape in [hook.clone(), ridge, back] {
            let set = [shape];
            let floor = occluder_floor(&set, 1, Fit::STRETCH);
            let mask = occluder_mask(&set, Fit::STRETCH, (w, h), ([1.0, 1.0], [0.0, 0.0]));
            let last = (HORIZON_BUCKETS - 1) as f32;
            for col in 0..w {
                let x = (col as f32 + 0.5) / w as f32;
                let f = floor[(x * last).round() as usize];
                // Texel rows wholly below the floor, a row of slack for the edge
                let below = (f * h as f32 - 1.0).floor().max(0.0) as u32;
                for row in 0..below {
                    assert_eq!(mask.texel((row * w + col) as usize) & 1, 1, "texel ({col}, {row}) under a floor of {f} at x {x}");
                }
            }
        }
        let floor = occluder_floor(&[hook], 1, Fit::STRETCH);
        assert_eq!(floor[(0.15 * (HORIZON_BUCKETS - 1) as f32) as usize], 0.0, "under the hook, past the outline's start");
        assert!(floor[(0.5 * (HORIZON_BUCKETS - 1) as f32) as usize] > 0.4, "between its ends");
    }

    /// The surface may stop at an occluder's floor only where every bar is cut
    /// by it: a skyline that one path ignores must not crop that path away
    #[test]
    fn the_floor_counts_only_skylines_every_bar_tests() {
        let low = Occluder { points: seg(0.0, 1.0, 0.8), closed: false };
        let high = Occluder { points: seg(0.0, 0.5, 0.4), closed: false };
        let rock = Occluder { points: seg(0.0, 1.0, 0.1), closed: true };
        let set = [low, high, rock];
        let all = occluder_floor(&set, 0b111, Fit::STRETCH);
        assert!((all[0] - 0.6).abs() < 1e-6, "the higher skyline wins: {}", all[0]);
        assert!((all[HORIZON_BUCKETS - 1] - 0.2).abs() < 1e-6, "only the low one spans the right");
        assert!(all.iter().all(|h| *h <= 0.6 + 1e-6), "a closed shape hides nothing below it");
        let partial = occluder_floor(&set, 0b001, Fit::STRETCH);
        assert!((partial[0] - 0.2).abs() < 1e-6, "one not cutting every bar is ignored");
        assert!(occluder_floor(&set, 0, Fit::STRETCH).iter().all(|h| *h == 0.0));
    }

    /// A bucket only partly under a skyline that ends mid-screen is not
    /// hidden: the floor would crop away bars that show beside it
    #[test]
    fn a_skyline_hides_no_bucket_past_its_own_ends() {
        let ridge = [Occluder { points: seg(0.2, 0.8, 0.5), closed: false }];
        let floor = occluder_floor(&ridge, 0b1, Fit::STRETCH);
        let last = (HORIZON_BUCKETS - 1) as f32;
        let (left, right) = ((0.2 * last).floor() as usize, (0.8 * last).ceil() as usize);
        assert_eq!(floor[left], 0.0, "bucket {left} is only partly under it");
        assert_eq!(floor[right], 0.0, "bucket {right} is only partly under it");
        assert!((floor[left + 1] - 0.5).abs() < 1e-6 && (floor[right - 1] - 0.5).abs() < 1e-6, "the buckets fully under it are");
    }

    /// The same point in the file has to land on the same feature of the
    /// picture whatever screen it is shown on, and cover-cropping is how a
    /// wallpaper daemon puts it there
    #[test]
    fn a_cover_fit_crops_the_overflow_and_centres_what_is_left() {
        // Same shape: nothing to crop, so nothing moves
        let same = Fit::cover((2560, 1440), (1920, 1080));
        assert!((same.sx - 1.0).abs() < 1e-5 && (same.sy - 1.0).abs() < 1e-5);
        assert!((same.map([0.25, 0.75])[0] - 0.25).abs() < 1e-5);

        // A 16:9 image on a 16:10 screen: height fits, width overflows and is
        // cropped evenly, so the centre holds and the edges pull inward
        let f = Fit::cover((1920, 1080), (1920, 1200));
        assert!((f.sy - 1.0).abs() < 1e-5, "the limiting axis fits exactly");
        assert!(f.sx > 1.1, "the other overflows: {}", f.sx);
        assert!((f.map([0.5, 0.5])[0] - 0.5).abs() < 1e-5, "the centre never moves");
        assert!(f.map([0.0, 0.0])[0] < 0.0, "the left edge is cropped away");
        assert!(f.map([1.0, 0.0])[0] > 1.0);
        // Uniform in both axes, so an angle survives the map
        let d = Fit::cover((3000, 1000), (1000, 1000));
        assert!((d.sx / d.sy - 3.0).abs() < 1e-4 || (d.sy - 1.0).abs() < 1e-5);
        // Nonsense in, identity out, rather than a NaN that draws nothing
        assert_eq!(Fit::cover((0, 0), (1920, 1080)), Fit::STRETCH);
    }

    /// Each WebP encoding stores the canvas differently, and all three must size
    #[test]
    fn webp_headers_give_the_canvas_size() {
        let riff = |fourcc: &[u8], body: &[u8]| {
            let mut v = b"RIFF\0\0\0\0WEBP".to_vec();
            v.extend_from_slice(fourcc);
            v.extend_from_slice(&(body.len() as u32).to_le_bytes());
            v.extend_from_slice(body);
            v.resize(v.len().max(30), 0);
            v
        };

        let bits: u32 = 3551 | (2245 << 14);
        let mut lossless = vec![0x2f];
        lossless.extend_from_slice(&bits.to_le_bytes());
        assert_eq!(size_of_image(&riff(b"VP8L", &lossless)), Some((3552, 2246)));

        let mut extended = vec![0u8; 4];
        extended.extend_from_slice(&1919u32.to_le_bytes()[..3]);
        extended.extend_from_slice(&1079u32.to_le_bytes()[..3]);
        assert_eq!(size_of_image(&riff(b"VP8X", &extended)), Some((1920, 1080)));

        let mut lossy = vec![0u8; 3];
        lossy.extend_from_slice(&[0x9d, 0x01, 0x2a]);
        lossy.extend_from_slice(&640u16.to_le_bytes());
        lossy.extend_from_slice(&480u16.to_le_bytes());
        assert_eq!(size_of_image(&riff(b"VP8 ", &lossy)), Some((640, 480)));

        assert_eq!(size_of_image(&riff(b"XXXX", &[0u8; 16])), None);
        assert_eq!(size_of_image(b"RIFF short"), None);
    }

    /// A normal has to be perpendicular ON SCREEN, not in NDC. NDC is square
    /// and a 16:9 output is not, so ignoring aspect leans every bar on a slope
    /// by a visible amount - and the editor, which works in pixels, would draw
    /// something the renderer never produced
    #[test]
    fn normals_are_perpendicular_on_screen_not_in_ndc() {
        // Pixel slope of exactly 45 degrees on 16:9. to_ndc doubles a
        // normalised delta, so dx_ndc = 2*dx_norm and dy_ndc = 2*dy_norm; for
        // dx_ndc * aspect == dy_ndc the normalised dx must be dy * 9/16
        let dy_norm = 0.5; // 0.75 -> 0.25
        let dx_norm = dy_norm * 9.0 / 16.0;
        let controls = vec![
            Control { x: 0.5 - dx_norm / 2.0, y: 0.75, scale: 1.0, angle: None, tension: 0.0 },
            Control { x: 0.5 + dx_norm / 2.0, y: 0.25, scale: 1.0, angle: None, tension: 0.0 },
        ];
        let aspect = 16.0 / 9.0;
        let (s, _) = resample(&controls, 3, false, false, aspect)[1];
        // Perpendicular to a 45-degree pixel slope is 45 degrees the other way
        assert!(
            (s.normal[0].abs() - s.normal[1].abs()).abs() < 0.02,
            "not 45 degrees in pixel space: {:?}",
            s.normal
        );
        // The same path at aspect 1.0 gives a measurably different lean, which
        // is precisely the bug this guards
        let (flat, _) = resample(&controls, 3, false, false, 1.0)[1];
        assert!(
            (flat.normal[0] - s.normal[0]).abs() > 0.05,
            "aspect made no difference, so it is not being applied"
        );
    }

    /// flip must reach EVERY bar, including one carrying an angle override.
    /// It did not, and the result was a single bar pointing the opposite way
    /// from all its neighbours
    #[test]
    fn flip_applies_to_angle_overrides_too() {
        let controls = vec![
            Control { x: 0.0, y: 0.5, scale: 1.0, angle: Some(0.0), tension: 0.0 },
            Control { x: 1.0, y: 0.5, scale: 1.0, angle: Some(0.0), tension: 0.0 },
        ];
        for (s, _) in resample(&controls, 6, true, false, 1.0) {
            assert!((s.normal[1] + 1.0).abs() < 1e-3, "override ignored flip: {:?}", s.normal);
        }
        // And upright flips as well
        let plain = vec![
            Control { x: 0.0, y: 0.4, scale: 1.0, angle: None, tension: 0.0 },
            Control { x: 1.0, y: 0.7, scale: 1.0, angle: None, tension: 0.0 },
        ];
        for (s, _) in resample(&plain, 6, true, true, 1.0) {
            assert_eq!(s.normal, [0.0, -1.0]);
        }
    }

    /// Fewer than two controls is a config mistake, not a crash
    #[test]
    fn degenerate_input_yields_usable_samples() {
        assert_eq!(resample(&[], 4, false, false, 1.0).len(), 4);
        let one = vec![Control { x: 0.5, y: 0.5, scale: 1.0, angle: None, tension: 0.0 }];
        let s = resample(&one, 3, false, false, 1.0);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].0.normal, [0.0, 1.0]);
    }

    /// Tension 0 has to be plain Catmull-Rom, or a saved path with no tension
    /// moves off its ridge
    #[test]
    fn zero_tension_is_catmull_rom() {
        let p = [[0.1, -0.4], [0.3, 0.2], [0.7, -0.1], [0.9, 0.6]];
        let span = Span::new(p, [0.0, 0.0]);
        for k in 0..=8 {
            let t = k as f32 / 8.0;
            for i in 0..2 {
                let cr = 0.5
                    * (2.0 * p[1][i]
                        + (p[2][i] - p[0][i]) * t
                        + (2.0 * p[0][i] - 5.0 * p[1][i] + 4.0 * p[2][i] - p[3][i]) * t * t
                        + (3.0 * p[1][i] - p[0][i] - 3.0 * p[2][i] + p[3][i]) * t * t * t);
                assert!((span.at(t)[i] - cr).abs() < 1e-5, "t {t}: {} against {cr}", span.at(t)[i]);
            }
        }
    }

    /// Tension 1 stops the tangent at a point, so two corners are joined by
    /// their straight chord, where tension 0 bows off it
    #[test]
    fn corners_join_by_straight_lines() {
        let off_chord = |controls: &[Control]| {
            densify(controls, 16).iter().map(|s| s.pos).any(|p| {
                controls.windows(2).all(|w| {
                    let (a, b) = (w[0].to_ndc(), w[1].to_ndc());
                    ((b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])).abs() > 1e-4
                })
            })
        };
        let corner = |x, y| Control { tension: 1.0, ..Control::at(x, y) };
        assert!(!off_chord(&[corner(0.1, 0.8), corner(0.4, 0.2), corner(0.9, 0.5)]));
        assert!(off_chord(&[Control::at(0.1, 0.8), Control::at(0.4, 0.2), Control::at(0.9, 0.5)]));
    }

    /// Points run in the order drawn, so a path can turn back on itself: out
    /// along the top, back along the bottom, the first bars on the way out.
    /// Coming back reverses the tangent, so those bars face the other side
    #[test]
    fn a_path_can_double_back() {
        let controls = [Control::at(0.1, 0.3), Control::at(0.9, 0.3), Control::at(0.9, 0.7), Control::at(0.1, 0.7)];
        let s = resample(&controls, 30, false, false, 1.0);
        let (first, last) = (s[0].0, s[29].0);
        assert!((first.pos[1] - 0.4).abs() < 0.05 && first.normal[1] > 0.9, "first bar {first:?}");
        assert!((last.pos[1] + 0.4).abs() < 0.05 && last.normal[1] < -0.9, "last bar {last:?}");
        assert!(s[0].0.pos[0] < s[5].0.pos[0], "out to the right");
        assert!(s[29].0.pos[0] < s[24].0.pos[0], "back to the left");
    }

    /// 170 and -170 degrees are twenty apart. Blending through zero would turn
    /// the bars between them upside down
    #[test]
    fn angles_blend_the_short_way() {
        let tilt = |x, a| Control { angle: Some(a), ..Control::at(x, 0.5) };
        for (s, _) in resample(&[tilt(0.0, 170.0), tilt(1.0, -170.0)], 9, false, false, 1.0) {
            assert!(s.normal[1] < -0.98, "bar turned up: {:?}", s.normal);
        }
        assert!((lerp_degrees(350.0, 10.0, 0.5) - 360.0).abs() < 1e-4);
        assert!((lerp_degrees(10.0, 60.0, 0.5) - 35.0).abs() < 1e-4);
    }

    /// tension pairs with points by index: a short entry is skipped without
    /// shifting the rest, a missing value is an even turn, a wild one clamped
    #[test]
    fn tension_pairs_with_points_by_index() {
        let path = PathConfig {
            points: vec![vec![0.0, 0.5], vec![0.2], vec![0.5, 0.5], vec![1.0, 0.5]],
            tension: Some(vec![1.0, 0.7, 5.0]),
            ..PathConfig::default()
        };
        let spec = PathSpec::from_config(&path, &CurveConfig::default(), 0, 0);
        let t: Vec<f32> = spec.controls.iter().map(|c| c.tension).collect();
        assert_eq!(t, [1.0, 1.0, 0.0]);
    }
}

#[cfg(test)]
mod against_ffprobe {
    /// Every JPEG in a folder sized as ffprobe sizes it:
    /// `CAVAWALL_JPEGS=<dir> cargo test --release jpegs_match -- --ignored`
    #[test]
    #[ignore = "needs a folder of JPEGs and ffprobe"]
    fn jpegs_match_ffprobe() {
        let dir = std::env::var_os("CAVAWALL_JPEGS").expect("CAVAWALL_JPEGS");
        let (mut checked, mut wrong) = (0, Vec::new());
        for entry in walk(std::path::Path::new(&dir)) {
            let ext = entry.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
            if !matches!(ext.as_deref(), Some("jpg" | "jpeg")) {
                continue;
            }
            checked += 1;
            if super::image_size(&entry) != crate::wallpaper::video::size(&entry) {
                wrong.push(entry);
            }
        }
        eprintln!("{checked} JPEGs checked");
        assert!(wrong.is_empty(), "sized unlike ffprobe: {wrong:?}");
    }

    fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() { out.extend(walk(&p)) } else { out.push(p) }
        }
        out
    }
}
