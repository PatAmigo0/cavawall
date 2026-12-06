//! Damage tracking: which pixels actually changed between frames.

pub mod geometry;
pub mod gpu;
pub mod look;
pub mod program;
pub mod scene;
pub mod view;

use super::*;

/// One raw cava sample as a fraction of full height. The vertex fetch
/// normalises a u16 by 65535, so damage has to use the same divisor
pub const BAR_UNIT: f32 = 1.0 / 65535.0;

/// Most damage rectangles sent per frame
///
/// Bars are bucketed into columns, one rect per moved bucket rather than one
/// per bar: this many buckets in a row, half as many mirrored, where each
/// bucket sends a band on both sides of the line. Rect COUNT costs a
/// compositor as well as area: measured with an SHM probe, 76 rects covering
/// a quarter of a band cost more than one rect of the same area
pub const DAMAGE_BUCKETS: usize = 16;

/// Masks a bucket index into range. Cheaper than the bounds check it replaces,
/// and unlike the check it cannot branch or panic inside the per-frame loop
const DAMAGE_MASK: usize = DAMAGE_BUCKETS - 1;

const _: () = assert!(DAMAGE_BUCKETS.is_power_of_two(), "DAMAGE_MASK needs a power of two");

/// The affine map from OUTPUT NDC into a surface that covers only
/// `(left, top, w, h)` of that output, as `(scale, offset, occ_map)`.
///
/// Margins count from the top and NDC counts from the bottom, so the vertical
/// half is the one that is easy to get wrong. Separated out from configure()
/// to be testable: a wrong sign here puts the bars off screen with nothing to
/// look at
pub(crate) fn surface_map(out: (u32, u32), rect: (u32, u32, u32, u32)) -> ([f32; 2], [f32; 2], [f32; 4]) {
    let (ow, oh) = (out.0 as f32, out.1 as f32);
    let (l, t, sw, sh) = (rect.0 as f32, rect.1 as f32, rect.2 as f32, rect.3 as f32);
    let bottom = oh - t - sh;
    (
        [ow / sw, oh / sh],
        [fma(-2.0, l, ow - sw) / sw, fma(-2.0, bottom, oh - sh) / sh],
        [l / ow, bottom / oh, sw / ow, sh / oh],
    )
}

/// gl_FragCoord to reveal-image coordinates, as `[a, b, c, d]` for
/// `uv = frag * (a, b) + (c, d)`: the surface's place on the output, the
/// output's y running down where the fragment's runs up, and the image
/// cropped onto the output by cover, as the wallpaper itself is
pub(crate) fn reveal_map(
    image: (u32, u32),
    output: (u32, u32),
    (left, top): (u32, u32),
    surface_height: u32,
) -> [f32; 4] {
    let fit = curve::Fit::cover(image, output);
    let (ow, oh) = (output.0.max(1) as f32, output.1.max(1) as f32);
    let (left, bottom) = (left as f32, (top + surface_height) as f32);
    [
        1.0 / (ow * fit.sx),
        -1.0 / (oh * fit.sy),
        (left / ow - fit.ox) / fit.sx,
        (bottom / oh - fit.oy) / fit.sy,
    ]
}

/// Where a row of bars sits, as fractions of the output, defaults filled in
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BarPlacement {
    pub left: f32,
    pub span: f32,
    /// Where the bars stand, from the top
    pub baseline: f32,
    /// How tall a full-volume bar is
    pub reach: f32,
    pub down: bool,
    /// Bars reach both ways from the baseline
    pub mirror: bool,
}

impl BarPlacement {
    /// Unset means the full width along the bottom, growing up. Clamped here
    /// so a typo cannot push the row off the output, where the compositor
    /// clips it and it silently half-disappears
    pub(crate) fn from_config(b: &BarConfig) -> Self {
        let left = b.left.unwrap_or(0.0).clamp(0.0, 0.99);
        // Floored before use as a bound: 1.0 - 0.99 is just under 0.01 in
        // f32, and a clamp whose minimum passes its maximum panics
        let room = (1.0 - left).max(0.01);
        Self {
            left,
            span: b.span.unwrap_or(1.0).clamp(0.01, room),
            baseline: b.baseline.unwrap_or(1.0).clamp(0.0, 1.0),
            reach: b.max_height.unwrap_or(1.0).clamp(0.01, 1.0),
            down: b.grow == Some(Grow::Down),
            mirror: b.mirror.unwrap_or(false),
        }
    }
}

/// The row's surface on a `w` x `h` output, in logical pixels
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Band {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
    /// The default row: full width, standing on the bottom edge. Anchored to
    /// that edge rather than placed by margins, so it follows a resize alone
    pub bottom_row: bool,
}

pub(crate) fn bar_band(p: &BarPlacement, w: u32, h: u32) -> Band {
    let (wf, hf) = (w as f32, h as f32);
    let width = ((p.span * wf).round() as u32).clamp(1, w.max(1));
    let left = ((p.left * wf).round() as u32).min(w.saturating_sub(width));
    let reach = if p.mirror { 2.0 * p.reach } else { p.reach };
    let height = ((reach * hf).ceil() as u32).clamp(1, h.max(1));
    let base = (p.baseline * hf).round();
    let top = if p.mirror {
        base - (height / 2) as f32
    } else if p.down {
        base
    } else {
        base - height as f32
    };
    let top = (top.max(0.0) as u32).min(h.saturating_sub(height));
    let bottom_row = !p.down && !p.mirror && left == 0 && width == w && top + height == h;
    Band { left, top, width, height, bottom_row }
}

/// Everything about damage that depends only on the surface size and the bar
/// layout, and therefore belongs on a configure rather than in a frame
///
/// A bar's x columns cannot move between frames, and neither can which bucket
/// it falls in. Computing them per bar per frame was an integer division, two
/// int-to-float conversions and five multiplies per bar, 45 times a second, for
/// answers that were identical every time
pub(crate) struct DamageMap {
    /// Bar index -> bucket, as a table rather than `i * BUCKETS / bars`.
    bucket_of: Box<[u8]>,
    /// Each bucket's pixel x-range, already widened and clamped
    bucket_x: [(i32, i32); DAMAGE_BUCKETS],
    /// Surface pixels per raw cava unit, along one bar: a sample straight to
    /// a pixel row. Mirrored, a bar reaches half the surface each way
    px_per_unit: f32,
    height: i32,
    /// How far below its tip a rounded cap reaches, in pixels
    cap_px: i32,
    shape: DamageShape,
}

/// What a moving tip changes besides itself, from the styles compiled in
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DamageShape {
    /// Bars hang from the top edge, so a height counts down from there
    pub down: bool,
    /// Bars reach both ways from the middle line, which a moved tip changes
    /// on both sides of
    pub mirror: bool,
    /// The rounding radius as a fraction of the bar width, 0 for square
    /// tips. A rounded cap reshapes the pixels just below the tip as well
    pub radius: f32,
    /// The whole bar's colour follows its height (`reveal_pulse`), so a
    /// moved bar changes from its base up
    pub whole_bar: bool,
}

impl DamageMap {
    pub(crate) fn new(
        bar_count: u32,
        bar_width: f32,
        bar_stride: f32,
        (width, height): (u32, u32),
        shape: DamageShape,
    ) -> Self {
        const _: () = assert!(DAMAGE_BUCKETS <= u8::MAX as usize, "bucket must fit a u8");
        let bars = bar_count as usize;
        // Mirrored, each bucket sends two rects, so half the buckets keep
        // the same budget
        let buckets = if shape.mirror { DAMAGE_BUCKETS / 2 } else { DAMAGE_BUCKETS };
        let (hw, iw) = (width as f32 * 0.5, width as i32);
        let mut bucket_of = vec![0u8; bars].into_boxed_slice();
        let mut bucket_x = [(i32::MAX, i32::MIN); DAMAGE_BUCKETS];
        for (i, slot) in bucket_of.iter_mut().enumerate() {
            let b = (i * buckets / bars.max(1)) & DAMAGE_MASK;
            *slot = b as u8;
            // Widened a pixel each way here, once, rather than per frame: the
            // NDC-to-pixel conversion rounds, and a rect one pixel short leaves
            // a stale line of the old bar on screen
            // The vertex shader's own edges, then its viewport transform
            let left = fma(bar_stride, i as f32, -1.0);
            let x0 = fma(left, hw, hw).floor() as i32 - 1;
            let x1 = fma(left + bar_width, hw, hw).ceil() as i32 + 1;
            bucket_x[b].0 = bucket_x[b].0.min(x0.clamp(0, iw));
            bucket_x[b].1 = bucket_x[b].1.max(x1.clamp(0, iw));
        }
        let reach = if shape.mirror { height as f32 * 0.5 } else { height as f32 };
        // The shader's own bound: r = min(Radius * bar width, bar height)
        let cap_px = (shape.radius * bar_width * hw).ceil() as i32;
        Self { bucket_of, bucket_x, px_per_unit: reach * BAR_UNIT, height: height as i32, cap_px, shape }
    }
}

/// Rectangles covering everything that moved, in EGL surface coordinates
///
/// Free rather than a method so it can be tested: it is pure arithmetic over
/// two height arrays, and an under-reported rect leaves a stale strip of the
/// old bar on screen that no test touching GL would catch either
///
/// The per-bar loop is a table lookup and four min/max with no arithmetic at
/// all; heights stay raw until the buckets are converted at the end, one
/// multiply each, so once per bucket instead of once per bar
///
/// EGL wants surface coordinates with the origin bottom-left, which is the
/// direction bar heights already run, so nothing has to be flipped
///
/// Sound because draw() repaints the WHOLE buffer every frame: the pixels
/// outside these rects are bit-identical to what the compositor already holds,
/// so telling it to keep them is true. An app rendering incrementally into an
/// aged back buffer would need EGL_BUFFER_AGE_EXT here; this one does not
pub(crate) fn damage_rects(frame: &[u16], prev: &[u16], map: &DamageMap, out: &mut [egl::Int]) -> usize {
    // Raw samples, not NDC: the comparison and the running extremes are all
    // integer, and only the buckets' extremes are ever converted
    let mut lo = [u16::MAX; DAMAGE_BUCKETS];
    let mut hi = [u16::MIN; DAMAGE_BUCKETS];
    for ((&new, &old), &b) in frame.iter().zip(prev).zip(map.bucket_of.iter()) {
        if new == old {
            continue;
        }
        // Masked, not indexed raw: the index is a u8 and the compiler cannot
        // prove it is under DAMAGE_BUCKETS, so a plain index puts a compare,
        // a branch and a panic path in this loop once per bar per frame
        let b = b as usize & DAMAGE_MASK;
        lo[b] = lo[b].min(new).min(old);
        hi[b] = hi[b].max(new).max(old);
    }

    let mut n = 0;
    for (b, (&lr, &hr)) in lo.iter().zip(hi.iter()).enumerate() {
        if lr > hr {
            continue; // nothing in this bucket moved
        }
        let (x0, x1) = map.bucket_x[b];
        // Along the bar from its base: the band the tips moved through,
        // widened a pixel for rounding and down by a rounded cap
        let lo = if map.shape.whole_bar {
            0
        } else {
            (f32::from(lr) * map.px_per_unit).floor() as i32 - 1 - map.cap_px
        };
        let hi = (f32::from(hr) * map.px_per_unit).ceil() as i32 + 1;
        // Snapped outward to a grid along the bar, so rects in different
        // columns share their edges. A compositor keeping damage as
        // horizontal bands, as pixman does, cuts a band at every distinct
        // edge; with 16 rects each on its own edges that came to 72 boxes for
        // one measured frame, past the limit at which Hyprland repaints the
        // bounding box instead
        let (lo, hi) = (lo.div_euclid(DAMAGE_GRID) * DAMAGE_GRID, (hi + DAMAGE_GRID - 1).div_euclid(DAMAGE_GRID) * DAMAGE_GRID);
        let mut push = |y0: i32, y1: i32| {
            let (y0, y1) = (y0.clamp(0, map.height), y1.clamp(0, map.height));
            if x1 > x0 && y1 > y0 {
                out[n..n + 4].copy_from_slice(&[x0, y0, x1 - x0, y1 - y0]);
                n += 4;
            }
        };
        if map.shape.mirror {
            // The same band on both sides of the middle line, or one rect
            // across it when the bands meet there
            let mid = map.height / 2;
            if lo <= 0 {
                push(mid - hi, mid + hi);
            } else {
                push(mid + lo, mid + hi);
                push(mid - hi, mid - lo);
            }
        } else if map.shape.down {
            push(map.height - hi, map.height - lo);
        } else {
            push(lo, hi);
        }
    }
    n
}

/// Each curve bar's place on the surface, for damage: its two base corners
/// and the way a full-height tip reaches from them, in pixels from the top
/// left. Laid out on configure, as `DamageMap` is
#[derive(Default)]
pub(crate) struct CurveDamage {
    bars: Box<[CurveBarPx]>,
    /// Bar index -> bucket: neighbours along a path share one
    bucket_of: Box<[u8]>,
    size: (f32, f32),
    shape: DamageShape,
}

#[derive(Clone, Copy)]
struct CurveBarPx {
    base: [[f32; 2]; 2],
    reach: [f32; 2],
    /// A pixel for rounding, and how far a rounded cap reshapes past the tip
    pad: f32,
}

impl CurveDamage {
    pub(crate) fn new(bars: &[curve::Bar], aspect: f32, output: (u32, u32), origin: (u32, u32), size: (u32, u32), shape: DamageShape) -> Self {
        let (hw, hh) = (output.0 as f32 * 0.5, output.1 as f32 * 0.5);
        let (l, t) = (origin.0 as f32, origin.1 as f32);
        // Output NDC to this surface's pixels, rows counting down
        let px = |p: [f32; 2]| [fma(p[0], hw, hw - l), fma(p[1], -hh, hh - t)];
        let count = bars.len().max(1);
        let placed = |b: &curve::Bar| {
            let c = curve::corners(b, aspect);
            let (b0, b1, tip) = (px(c[0]), px(c[1]), px(c[2]));
            let width = (b1[0] - b0[0]).hypot(b1[1] - b0[1]);
            CurveBarPx { base: [b0, b1], reach: [tip[0] - b0[0], tip[1] - b0[1]], pad: fma(shape.radius, width, 1.0) }
        };
        Self {
            bars: bars.iter().map(placed).collect(),
            bucket_of: (0..bars.len()).map(|i| ((i * DAMAGE_BUCKETS / count) & DAMAGE_MASK) as u8).collect(),
            size: (size.0 as f32, size.1 as f32),
            shape,
        }
    }
}

/// Boxes covering every curve bar that moved, in surface pixels from the top
/// left: per bucket of neighbouring bars and side of the path, the box their
/// tips moved through.
/// None when no layout is held yet, for the whole surface
pub(crate) fn curve_damage_rects(frame: &[u16], prev: &[u16], map: &CurveDamage, out: &mut [[i32; 4]]) -> Option<usize> {
    if map.bars.is_empty() {
        return None;
    }
    let mut boxes = [[f32::MAX, f32::MAX, f32::MIN, f32::MIN]; DAMAGE_RECTS];
    let sides: &[f32] = if map.shape.mirror { &[1.0, -1.0] } else { &[1.0] };
    for (((&new, &old), bar), &b) in frame.iter().zip(prev).zip(map.bars.iter()).zip(map.bucket_of.iter()) {
        if new == old {
            continue;
        }
        // The stretch along the bar its tip moved through, or all of it when
        // the colour follows the height
        let lo = if map.shape.whole_bar { 0.0 } else { f32::from(new.min(old)) * BAR_UNIT };
        let hi = f32::from(new.max(old)) * BAR_UNIT;
        for (s, &side) in sides.iter().enumerate() {
            let bx = &mut boxes[(b as usize * sides.len() + s) & (DAMAGE_RECTS - 1)];
            for h in [lo * side, hi * side] {
                for base in bar.base {
                    let (x, y) = (fma(bar.reach[0], h, base[0]), fma(bar.reach[1], h, base[1]));
                    bx[0] = bx[0].min(x - bar.pad);
                    bx[1] = bx[1].min(y - bar.pad);
                    bx[2] = bx[2].max(x + bar.pad);
                    bx[3] = bx[3].max(y + bar.pad);
                }
            }
        }
    }
    let (w, h) = (map.size.0 as i32, map.size.1 as i32);
    let mut n = 0;
    for [x0, y0, x1, y1] in boxes {
        let (x0, y0) = (snap(x0, false).clamp(0, w), snap(y0, false).clamp(0, h));
        let (x1, y1) = (snap(x1, true).clamp(0, w), snap(y1, true).clamp(0, h));
        if x1 > x0 && y1 > y0 && n < out.len() {
            out[n] = [x0, y0, x1 - x0, y1 - y0];
            n += 1;
        }
    }
    Some(n)
}

/// `v` rounded out to the damage grid, down or `up`, so boxes share edges
const fn snap(v: f32, up: bool) -> i32 {
    if up {
        (v.ceil() as i32 + DAMAGE_GRID - 1).div_euclid(DAMAGE_GRID) * DAMAGE_GRID
    } else {
        (v.floor() as i32).div_euclid(DAMAGE_GRID) * DAMAGE_GRID
    }
}

/// The grid damage rect edges snap to along a bar, in pixels
const DAMAGE_GRID: i32 = 16;

/// The most damage boxes one frame sends: mirrored curve bars take a box per
/// side of the path for each bucket
pub const DAMAGE_RECTS: usize = DAMAGE_BUCKETS * 2;

/// The smallest height change, in raw cava units, that can move a bar edge a
/// whole pixel on a surface whose longest bar spans `extent_px` pixels
///
/// Rounded down, so a step that does move a pixel is never treated as too
/// small; never zero, so equal heights still count as unchanged
pub(crate) fn pixel_step(extent_px: u32) -> u16 {
    (1.0 / (extent_px.max(1) as f32 * BAR_UNIT)).floor().clamp(1.0, f32::from(u16::MAX)) as u16
}

/// The longest full-volume bar of a curve, in pixels: `reach` is the largest
/// bar's in output NDC, which the vertex shader halves onto the output height
pub(crate) fn curve_extent(reach: f32, output_height_px: u32) -> u32 {
    (reach * 0.5 * output_height_px as f32).ceil() as u32
}

/// A circle's full-volume bar, in pixels: from the hole to the rim of a
/// square surface `size_px` across
pub(crate) fn circle_extent(inner_radius: f32, size_px: u32) -> u32 {
    let radius = 0.5 * size_px as f32;
    fma(-inner_radius, radius, radius).ceil() as u32
}

/// Whether drawing `frame` over the presented `prev` would change the picture
///
/// cava's smoothing keeps nudging heights by a few units long after the bars
/// look still, and every one of those frames used to cost a draw, a commit
/// and a compositor pass. Compared against what is on screen rather than the
/// last frame read, so slow drift adds up and is drawn once it reaches a pixel
///
/// The flat frame before parking always counts, or the last sliver of every
/// bar stays on screen until the music comes back. A single bar touching
/// zero does not: bars at the noise floor flicker between zero and a few
/// units on nearly every frame, and counting that drew every frame
pub(crate) fn moved_visibly(frame: &[u16], prev: &[u16], step: u16) -> bool {
    frame.iter().zip(prev).any(|(n, o)| n.abs_diff(*o) >= step) || (frame.iter().all(|n| *n == 0) && prev.iter().any(|o| *o != 0))
}

