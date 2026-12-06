//! Occluders, the shapes bars hide behind: a mask texture of which ones
//! cover each pixel, and the floor their skylines set

use super::*;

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
pub(super) trait Texel: Copy + Default + PartialEq + std::ops::BitXorAssign {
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
pub(super) fn fill<T: Texel>(occluders: &[Occluder], fit: Fit, (w, h): (u32, u32), map: ([f32; 2], [f32; 2])) -> Vec<T> {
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
