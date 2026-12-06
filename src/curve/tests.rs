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
