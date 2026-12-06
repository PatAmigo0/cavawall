//! Turning authored control points into one GPU sample per bar
//!
//! Runs on configure, never per frame: the result is a static buffer the
//! vertex shader indexes by `gl_InstanceID`, so a curve costs what a straight
//! row costs - one float per bar per frame, and no path maths in `draw()`

use crate::config::{CurveConfig, PaletteSlot, PathConfig};
use crate::math::{fma, lerp};

mod mask;
mod path;

pub use mask::*;
pub use path::*;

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

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::suboptimal_flops, clippy::manual_midpoint, clippy::decimal_bitwise_operands, reason = "tests compare exact values and keep their maths independent of the code they check")]
mod tests;
