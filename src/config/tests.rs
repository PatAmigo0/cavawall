use super::*;

/// A path drawn on the strength of a point the geometry then drops would
/// leave the bar buffers sized for nothing
#[test]
fn a_point_that_is_no_number_does_not_count() {
    assert!(usable_point(&[0.1, 0.5]));
    assert!(!usable_point(&[f32::NAN, 0.5]));
    assert!(!usable_point(&[0.1, f32::INFINITY]));
    assert!(!usable_point(&[0.1]));
    let path = PathConfig { points: vec![vec![f32::NAN, 0.5], vec![0.2, 0.5]], ..PathConfig::default() };
    assert!(!path.is_drawn(), "one usable point is no path");
}

fn stop(hex: &str) -> ConfigColor {
    ConfigColor::Simple(hex.to_string())
}

fn roled(hex: &str, role: &str) -> ConfigColor {
    ConfigColor::Complex(HexColorConfig {
        hex: hex.to_string(),
        alpha: Some(0.5),
        role: Some(role.to_string()),
    })
}

/// The regression this ordering exists for: a HashMap hands back its keys in
/// an arbitrary, per-process order, so the only way to see the bug is to
/// check that the ORDER IS RECOVERED rather than that some iteration happens
/// to come out right
#[test]
fn stops_sort_by_trailing_number_not_string() {
    let colors: HashMap<String, ConfigColor> = (1..=12)
        .map(|i| (format!("c{i}"), stop(&format!("#{i:02x}0000"))))
        .collect();
    let got: Vec<[f32; 4]> = resolve_stops(&ordered_stops(&colors), None);
    let reds: Vec<u8> = got.iter().map(|c| (c[0] * 255.0).round() as u8).collect();
    // A plain string sort would give 1, 10, 11, 12, 2, 3, ...
    assert_eq!(reds, (1..=12).collect::<Vec<u8>>());
}

#[test]
fn upstream_naming_also_orders() {
    let colors: HashMap<String, ConfigColor> = (1..=8)
        .map(|i| {
            (
                format!("gradient_color_{i}"),
                stop(&format!("#{i:02x}0000")),
            )
        })
        .collect();
    let reds: Vec<u8> = resolve_stops(&ordered_stops(&colors), None)
        .iter()
        .map(|c| (c[0] * 255.0).round() as u8)
        .collect();
    assert_eq!(reds, (1..=8).collect::<Vec<u8>>());
}

#[test]
fn role_resolves_from_scheme_and_keeps_alpha() {
    let stops = vec![roled("#000000", "mauve")];
    let scheme = HashMap::from([("mauve".to_string(), "ff8000".to_string())]);
    let got = resolve_stops(&stops, Some(&scheme));
    assert_eq!(got[0][0], 1.0);
    assert!((got[0][1] - 0.501_960_8).abs() < 1e-6);
    assert_eq!(got[0][2], 0.0);
    assert_eq!(got[0][3], 0.5, "alpha must come from the config, not the scheme");
}

/// Every one of these must land on the static hex rather than on a hole: a
/// machine with no scheme source, a stop with no role, a role the scheme does
/// not carry, and a value that will not parse
#[test]
fn every_miss_falls_back_to_static_hex() {
    let empty: HashMap<String, String> = HashMap::new();
    let junk = HashMap::from([("mauve".to_string(), "not-a-colour".to_string())]);
    for scheme in [None, Some(&empty), Some(&junk)] {
        let got = resolve_stops(&[roled("#00ff00", "mauve")], scheme);
        assert_eq!(got[0], [0.0, 1.0, 0.0, 0.5]);
    }
    // No role at all
    assert_eq!(resolve_stops(&[stop("#0000ff")], Some(&junk))[0], [0.0, 0.0, 1.0, 1.0]);
}

#[test]
fn hex_accepts_both_spellings_and_rejects_junk() {
    assert_eq!(try_color_from_hex("#ffffff", 1.0), Some([1.0, 1.0, 1.0, 1.0]));
    assert_eq!(try_color_from_hex("ffffff", 1.0), Some([1.0, 1.0, 1.0, 1.0]));
    for bad in ["", "#fff", "#gggggg", "#12345", "#1234567"] {
        assert!(try_color_from_hex(bad, 1.0).is_none(), "{bad} should not parse");
    }
}

/// The layout the fragment shader's std430 block declares. If these two ever
/// disagree the result is silent garbage, so the count and the padding are
/// pinned here rather than left to be re-derived by eye.
/// A one-colour `[colors]` must still give the shader two stops to mix
/// between, or its unconditional `size - 2` index goes negative
#[test]
fn a_lone_stop_is_uploaded_twice() {
    let buf = gradient_buffer(&[[[0.25, 0.5, 0.75, 1.0]]]);
    assert_eq!(&buf[0..4], &2i32.to_le_bytes(), "count reported to the shader");
    assert_eq!(buf.len(), 16 + 2 * 16);
    assert_eq!(&buf[16..32], &buf[32..48], "both stops identical");
    assert_eq!(uploaded_stops(1), 2);
    assert_eq!(uploaded_stops(8), 8);
}

/// Flattening toward the palette's own mean keeps a warm palette warm.
/// A fixed grey would introduce a colour the scheme never had
#[test]
fn the_matte_tone_is_the_palette_itself() {
    let mean = palette_mean(&[[1.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 0.5]]);
    assert!((mean[0] - 0.5).abs() < 1e-6 && (mean[2] - 0.5).abs() < 1e-6);
    assert!(mean[1].abs() < 1e-6, "no green went in, none comes out");
    // Alpha is not a colour and takes no part in it
    assert_eq!(palette_mean(&[[0.2, 0.4, 0.6, 0.1]]), [0.2, 0.4, 0.6]);
    assert_eq!(palette_mean(&[]), [0.0; 3]);
}

#[test]
fn gradient_buffer_matches_std430_layout() {
    let buf = gradient_buffer(&[[[1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0]]]);
    assert_eq!(&buf[0..4], &2i32.to_le_bytes());
    assert_eq!(&buf[4..8], &1.0f32.to_le_bytes(), "stop_span, count - 1");
    assert_eq!(&buf[8..12], &0i32.to_le_bytes(), "last_pair, count - 2");
    assert_eq!(&buf[12..16], &[0u8; 4], "vec4 alignment padding");
    // A lone stop is doubled, so the shader still sees a pair
    let one = gradient_buffer(&[[[1.0, 0.0, 0.0, 1.0]]]);
    assert_eq!((&one[0..4], &one[4..8], &one[8..12]), (&2i32.to_le_bytes()[..], &1.0f32.to_le_bytes()[..], &0i32.to_le_bytes()[..]));
    assert_eq!(buf.len(), 16 + 2 * 16);
    assert_eq!(&buf[16..20], &1.0f32.to_le_bytes());
}

/// Both spellings have to parse, and mean what they say: the shorthand is
/// what every existing config is written in, and dropping it would break
/// every curve anyone has already authored
#[test]
fn a_curve_reads_as_one_path_or_many() {
    // Deserialised as the curve map itself: the surrounding Config wants
    // half a dozen unrelated sections that say nothing about a curve
    let short: HashMap<String, CurveConfig> = toml::from_str(
        r"
        [abc]
        bars = 27
        height = 0.10
        upright = true
        points = [[0.1, 0.2], [0.3, 0.4]]
        ",
    )
    .expect("shorthand parses");
    let curve = &short["abc"];
    let paths = curve.paths();
    assert_eq!(paths.len(), 1, "the top level is the one path");
    assert_eq!(paths[0].points.len(), 2);
    assert_eq!(paths[0].height, Some(0.10));
    assert_eq!(paths[0].upright, Some(true));
    assert_eq!(curve.bars, Some(27));

    let many: HashMap<String, CurveConfig> = toml::from_str(
        r"
        [abc]
        bars = 40
        occlude = [[0.0, 0.5], [1.0, 0.5]]

        [[abc.path]]
        height = 0.20
        points = [[0.1, 0.2], [0.3, 0.4]]

        [[abc.path]]
        height = 0.05
        flip = true
        points = [[0.6, 0.3], [0.9, 0.3]]
        ",
    )
    .expect("path blocks parse");
    let curve = &many["abc"];
    let paths = curve.paths();
    assert_eq!(paths.len(), 2);
    // Each path keeps its own geometry; the silhouette stays shared
    assert_eq!(paths[0].height, Some(0.20));
    assert_eq!(paths[1].height, Some(0.05));
    assert_eq!(paths[1].flip, Some(true));
    assert_eq!(paths[0].flip, None);
    assert_eq!(curve.occlude.as_ref().unwrap().len(), 2);
    assert!(curve.points.is_none(), "path blocks replace the shorthand");
}

/// Every way a config can name a silhouette lands in one list of bits,
/// and each path's mask says exactly which of them cut it
#[test]
fn occluders_resolve_to_bits_and_masks() {
    let c: HashMap<String, CurveConfig> = toml::from_str(
        r#"
        [k]
        occlude = [[0.0, 0.9], [1.0, 0.9]]
        [[k.occluder]]
        name = "ridge"
        points = [[0.0, 0.5], [1.0, 0.5]]
        [[k.occluder]]
        name = "tree"
        shape = "closed"
        points = [[0.2, 0.2], [0.3, 0.2], [0.25, 0.4]]
        [[k.occluder]]
        name = "stray"
        points = [[0.5, 0.5]]
        [[k.path]]
        points = [[0.0, 0.6], [1.0, 0.6]]
        [[k.path]]
        points = [[0.0, 0.6], [1.0, 0.6]]
        cut_by = ["tree", "nope"]
        [[k.path]]
        points = [[0.0, 0.6], [1.0, 0.6]]
        occlude = [[0.0, 0.3], [1.0, 0.3]]
        [[k.path]]
        points = [[0.0, 0.6], [1.0, 0.6]]
        clip = false
        [[k.path]]
        points = [[0.0, 0.6], [1.0, 0.6]]
        cut_by = []
        "#,
    )
    .expect("parses");
    let o = c["k"].occlusion();
    // ridge, tree, the shared one, then the third path's own; the one
    // point "stray" is no shape at all
    assert_eq!(o.shapes.len(), 4);
    assert_eq!(o.shapes[1].1, OccluderShape::Closed);
    assert_eq!(o.shapes[3].1, OccluderShape::Skyline);
    assert_eq!(o.masks, vec![0b0111, 0b0010, 0b1000, 0, 0]);

    // The shorthand is one path, cut by every shared shape
    let short: HashMap<String, CurveConfig> =
        toml::from_str("[k]\npoints = [[0.0, 0.5], [1.0, 0.5]]\nocclude = [[0.0, 0.2], [1.0, 0.2]]")
            .expect("parses");
    assert_eq!(short["k"].occlusion().masks, vec![1]);
}

/// The shipped config is what install.sh copies into ~/.config, so a
/// version of it that does not parse is a broken install, not a stale
/// comment. It shipped that way once: a circle block had been pasted into
/// the middle of a sentence in the [scheme] comment, and the tail of that
/// sentence became a second [colors] table header
#[test]
fn the_shipped_config_parses() {
    let text = include_str!("../../config.toml");
    let cfg: Config = toml::from_str(text).expect("config.toml deserialises");
    assert!(!cfg.colors.is_empty(), "a palette is not optional");
    assert!(cfg.general.framerate > 0);
}

/// A palette reads as an array or as a `[colors]`-style table, in the
/// table's numbered order, and is written back as the array
#[test]
fn a_palette_reads_both_ways_and_writes_an_array() {
    let w: WallpaperConfig = toml::from_str(
        r##"
        colors = ["#ff0000", { hex = "#00ff00", alpha = 0.5, role = "green" }]
        [[curve.path]]
        points = [[0.0, 0.5], [1.0, 0.5]]
        [curve.path.colors]
        c10 = "#0000aa"
        c2 = "#000022"
        "##,
    )
    .expect("parses");
    let own = w.colors.as_ref().expect("wallpaper palette");
    assert_eq!(own.0.len(), 2);
    assert_eq!(own.0[1].hex(), "#00ff00");
    assert!(own.0[1].has_role() && !own.0[0].has_role());
    let path = w.curve.as_ref().unwrap().paths()[0].colors.clone().expect("path palette");
    assert_eq!(path.0.iter().map(ConfigColor::hex).collect::<Vec<_>>(), ["#000022", "#0000aa"], "c2 before c10");
    let out = toml::to_string(&toml::Value::try_from(&w).unwrap()).unwrap();
    let back: WallpaperConfig = toml::from_str(&out).expect("what is written reads back");
    assert_eq!(back.colors, w.colors, "{out}");
    assert_eq!(back.curve.unwrap().paths()[0].colors.as_ref(), Some(&path), "{out}");
}

/// Several palettes: the header still describes the first, each palette
/// lands where its slot says, and each is followed by its mean
#[test]
fn several_palettes_pack_back_to_back_with_their_means() {
    let base: &[[f32; 4]] = &[[1.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], [0.0, 1.0, 0.0, 1.0]];
    let lone: &[[f32; 4]] = &[[0.5, 0.5, 0.5, 0.25]];
    let slots = palette_slots(&[3, 1]);
    assert_eq!(slots, [PaletteSlot { first: 0, stops: 3 }, PaletteSlot { first: 4, stops: 2 }]);
    let buf = gradient_buffer(&[base, lone]);
    let stop = |i: usize| -> [f32; 4] {
        let at = 16 + i * 16;
        std::array::from_fn(|k| f32::from_le_bytes(buf[at + k * 4..at + k * 4 + 4].try_into().unwrap()))
    };
    assert_eq!(&buf[0..4], &3i32.to_le_bytes(), "the header is the first palette's");
    assert_eq!(buf.len(), 16 + (3 + 1 + 2 + 1) * 16);
    assert_eq!(stop(3), [1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0, 1.0], "the first palette's mean");
    assert_eq!(stop(4), lone[0]);
    assert_eq!(stop(5), lone[0], "a lone stop is still doubled");
    assert_eq!(stop(6), [0.5, 0.5, 0.5, 1.0]);
    // One palette is laid out exactly as it always was: no mean
    assert_eq!(gradient_buffer(&[base]).len(), 16 + 3 * 16);
    assert_eq!(palette_slots(&[3]), [PaletteSlot { first: 0, stops: 3 }]);
}

/// A path's own count is its count; only the paths without one share.
/// Paths with nothing to draw neither ask nor share
#[test]
fn own_counts_add_and_the_rest_share() {
    let c: HashMap<String, CurveConfig> = toml::from_str(
        r"
        [all]
        bars = 99
        [[all.path]]
        bars = 3
        points = [[0.0, 0.5], [0.5, 0.5]]
        [[all.path]]
        bars = 10
        points = [[0.5, 0.5], [1.0, 0.5]]
        [mixed]
        [[mixed.path]]
        bars = 4
        points = [[0.0, 0.5], [0.5, 0.5]]
        [[mixed.path]]
        points = [[0.5, 0.5], [1.0, 0.5]]
        [[mixed.path]]
        bars = 50
        points = [[0.5, 0.5]]
        [short]
        bars = 27
        points = [[0.1, 0.2], [0.3, 0.4]]
        [empty]
        points = [[0.1, 0.2]]
        ",
    )
    .expect("parses");
    assert_eq!(c["all"].counts(), (13, false), "every path names its count: the curve's bars go unused");
    assert_eq!(c["mixed"].counts(), (4, true), "a one-point path asks for nothing");
    assert_eq!(c["short"].counts(), (0, true), "the shorthand shares the curve's bars");
    assert!(c["short"].is_drawable());
    assert!(!c["empty"].is_drawable());
    assert_eq!(c["empty"].counts(), (0, false));
}

/// Through a stow link to the file it names: the link stays a link, the
/// file it points at changes, and no temp file is left beside either
#[test]
fn a_file_is_replaced_whole_through_its_link() {
    let dir = std::env::temp_dir().join(format!("cavawall-replace-{}", std::process::id()));
    let (real, link) = (dir.join("real").join("config.toml"), dir.join("config.toml"));
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "old").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    replace_file(&link, b"new").unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "still a link");
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
    let strays = |d: &std::path::Path| std::fs::read_dir(d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).count();
    assert_eq!(strays(&dir) + strays(real.parent().unwrap()), 0, "no temp file left");
    replace_file(&dir.join("fresh").join("new.toml"), b"made").unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("fresh/new.toml")).unwrap(), "made", "a file not there yet, and its directory");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_broken_wallpaper_file_is_an_error_and_a_missing_one_is_not() {
    let dir = std::env::temp_dir().join(format!("cavawall-load-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("wallpapers")).unwrap();
    assert!(matches!(WallpaperConfig::load(&dir, "absent"), Ok(None)));
    std::fs::write(WallpaperConfig::path(&dir, "bad"), "mode = [").unwrap();
    let err = WallpaperConfig::load(&dir, "bad").expect_err("a typo is reported");
    assert!(err.contains("bad.toml"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Turning a wallpaper off and on again edits its file in place, keeps
/// what is hand-written there, and leaves no empty file behind
#[test]
fn disabling_edits_the_file_in_place() {
    let dir = std::env::temp_dir().join(format!("cavawall-disable-{}", std::process::id()));
    let key = "0123456789abcdef";
    WallpaperConfig::set_disabled(&dir, key, true).expect("creates the file");
    let w = WallpaperConfig::load(&dir, key).unwrap().expect("written");
    assert!(w.is_disabled());
    WallpaperConfig::set_disabled(&dir, key, false).expect("removes the key");
    assert!(!WallpaperConfig::path(&dir, key).exists(), "nothing left in it, so it goes");

    let path = WallpaperConfig::path(&dir, key);
    std::fs::write(&path, "# mine\nmode = \"circle\" # round\n\n[circle]\nbars = 30\n").unwrap();
    WallpaperConfig::set_disabled(&dir, key, true).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# mine") && text.contains("# round"), "{text}");
    let w = WallpaperConfig::load(&dir, key).unwrap().unwrap();
    assert!(w.is_disabled() && w.mode == Some(Mode::Circle));
    WallpaperConfig::set_disabled(&dir, key, false).unwrap();
    let w = WallpaperConfig::load(&dir, key).unwrap().expect("the figure stays");
    assert!(!w.is_disabled() && w.circle.and_then(|c| c.bars) == Some(30));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A wallpaper's own rate survives a save, and an unset one is not written
#[test]
fn a_wallpaper_can_carry_its_own_framerate() {
    let w: WallpaperConfig = toml::from_str("mode = \"bars\"\nframerate = 30\n").unwrap();
    assert_eq!(w.framerate, Some(30));
    let out = toml::to_string(&toml::Value::try_from(&w).unwrap()).unwrap();
    assert!(out.contains("framerate = 30"), "{out}");
    let none = toml::to_string(&toml::Value::try_from(WallpaperConfig::default()).unwrap()).unwrap();
    assert!(!none.contains("framerate"), "{none}");
}
