//! One set of settings and what drawing them takes: the figure, its bar
//! count, palettes and program, resolved once against one wallpaper. Every
//! monitor showing that wallpaper draws the same look

use crate::*;
use crate::scene::{Uniform, Value};

/// A wallpaper's or a path's own palette with every stop that will not parse
/// dropped, each named; None when nothing is left of it, so it inherits
fn usable_palette(palette: Option<&Palette>, what: &str) -> Option<Vec<ConfigColor>> {
    let stops: Vec<ConfigColor> = palette?
        .0
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            let ok = config::try_color_from_hex(c.hex(), 1.0).is_some();
            if !ok {
                say!("{what}: colour {} = {:?} is not a colour; dropped", i + 1, c.hex());
            }
            ok
        })
        .map(|(_, c)| c.clone())
        .collect();
    (!stops.is_empty()).then_some(stops)
}

/// The reveal image's file and size. Read again whenever a scene needs its
/// pixels: GL keeps its own copy, so holding them here would only double them
pub struct Reveal {
    pub path: PathBuf,
    pub size: (u32, u32),
    /// Decoded at startup, taken by the first upload
    pub pixels: Option<cavawall::wallpaper::qoi::Image>,
}

impl Reveal {
    /// The pixels, from memory the first time and from the file after
    pub fn take_pixels(&mut self) -> Option<cavawall::wallpaper::qoi::Image> {
        self.pixels.take().or_else(|| cavawall::wallpaper::qoi::decode(&fs::read(&self.path).ok()?))
    }
}

/// What the wallpaper chose for one figure, resolved
pub struct Look {
    /// The wallpaper resolved against, and whether it has settings of its own
    pub key: Option<String>,
    pub own_settings: bool,
    pub mode: Mode,
    pub bar_count: u32,
    /// Where `bar_count` came from, for `status`
    pub bars_from: String,
    /// The count the shell's setting is compared with, and whether it follows
    pub bars_pool: u32,
    pub bars_follow_shell: bool,
    pub framerate: u32,
    pub framerate_from: &'static str,
    /// What cava is asked for: one more than drawn for an odd stereo count
    pub cava_bars: u32,
    /// Which row of the analysis feeds this look
    pub row: usize,
    pub bar_width: f32,
    pub bar_stride: f32,
    pub bars_at: BarPlacement,
    pub damage_shape: DamageShape,
    pub circle: geometry::CircleGeom,
    pub curve_paths: Box<[curve::PathSpec]>,
    /// Occluders as authored, in image coordinates; index i is mask bit 1 << i
    pub occluders: Box<[curve::Occluder]>,
    /// The bits every bar tests: only those occluders can cut the surface
    pub common_mask: u16,
    pub curve_fit: FitMode,
    /// The wallpaper's pixel size, when its format could be read
    pub curve_image: Option<(u32, u32)>,
    /// Every palette in upload order, each in gradient order: the wallpaper's
    /// first, then each curve path's own
    pub palettes: Box<[Vec<ConfigColor>]>,
    pub palette_slots: Box<[PaletteSlot]>,
    /// The wallpaper's own palette or config.toml's, for `status`
    pub palette_from: &'static str,
    /// `[scheme] colors`, and some stop has a role to follow
    pub follow_colors: bool,
    /// The gradient as the shaders read it, re-resolved on a new scheme
    pub gradient: Vec<u8>,
    pub reveal: Option<Reveal>,
    pub defines: String,
    /// Uniforms fixed for the look; only the matte tone follows the palette
    pub uniforms: Vec<Uniform>,
    /// The GLSL ES sources the plugin compiles, when it draws
    pub es_sources: Option<(String, String)>,
    /// The engine's newest frame, a height a bar
    pub frame: Box<[u16]>,
    pub gl: Option<LookGl>,
}

/// A look's GL objects, shared by every view drawing it
pub struct LookGl {
    pub program: u32,
    pub gradient_ssbo: u32,
    /// The reveal image on texture unit 1, or 0
    pub reveal_texture: u32,
}

/// A wallpaper key and its image size, as `wallpaper::describe` gives them
pub type Wallpaper = (String, Option<(u32, u32)>);

impl Look {
    /// The settings `config` gives `wallpaper`, or None when that wallpaper
    /// has cavawall turned off
    #[expect(clippy::too_many_lines, reason = "one pass over the settings, in the order they depend on each other")]
    pub fn resolve(config: &Config, config_dir: &std::path::Path, config_path: &std::path::Path, wallpaper: Option<&Wallpaper>, legacy_curves: &HashSet<String>) -> Option<Self> {
        let curve_key = wallpaper.map(|(key, _)| key.clone());
        // One wallpaper's typo must not stop the visualiser: said, and skipped
        let per_wallpaper = curve_key.as_ref().and_then(|key| {
            WallpaperConfig::load(config_dir, key).unwrap_or_else(|e| {
                say!("{e}; drawing config.toml's defaults on this wallpaper");
                None
            })
        });
        if per_wallpaper.as_ref().is_some_and(WallpaperConfig::is_disabled) {
            return None;
        }
        let configured_mode = per_wallpaper.as_ref().and_then(|w| w.mode).or(config.general.mode).unwrap_or_default();
        // cava's rate, so startup-only like the bar count; cava refuses 0
        let (framerate, framerate_from) = match per_wallpaper.as_ref().and_then(|w| w.framerate) {
            Some(n) => (n.clamp(1, 360), "wallpaper"),
            None => (config.general.framerate, "config"),
        };
        let bars_config = per_wallpaper
            .as_ref()
            .and_then(|w| w.bars.as_ref())
            .map_or_else(|| config.bars.clone(), |o| o.apply(&config.bars));
        let circle_config = per_wallpaper.as_ref().and_then(|w| w.circle.as_ref()).or(config.circle.as_ref());
        let own_settings = per_wallpaper.is_some() || curve_key.as_ref().is_some_and(|k| legacy_curves.contains(k));
        let active_curve = (configured_mode == Mode::Curve)
            .then(|| {
                let key = curve_key.clone()?;
                let found = per_wallpaper
                    .as_ref()
                    .and_then(|w| w.curve.as_ref())
                    .or_else(|| config.curves.as_ref()?.get(&key))
                    .filter(|c| c.is_drawable());
                if found.is_none() && debug_enabled() {
                    say!("no curve with a path to draw for wallpaper {key}, falling back to bars");
                }
                found
            })
            .flatten();
        // A curve path's own count is exact; the paths that name none share one
        // more count by length. That shared count, most specific first: the
        // figure's own, this wallpaper's `[bars] amount`, the shell's setting,
        // config.toml. A count set for one wallpaper has to beat the shell's
        // global one, or editing it does nothing while `[scheme] bars` is on
        let (own, shares) = active_curve.map_or((0, true), CurveConfig::counts);
        let specific = match configured_mode {
            Mode::Circle => circle_config.and_then(|c| c.bars).map(|n| (n, "circle")),
            Mode::Curve => active_curve.and_then(|c| c.bars).map(|n| (n, "curve")),
            Mode::Bars => None,
        }
        .or_else(|| per_wallpaper.as_ref().and_then(|w| w.bars.as_ref()?.amount).map(|n| (n, "wallpaper")));
        // Watched whenever nothing more specific set the shared count and some
        // path shares it, even if the shell has none yet, so setting one there
        // takes effect
        let follow_bars = config.scheme.as_ref().and_then(|s| s.bars).unwrap_or(false);
        let bars_follow_shell = follow_bars && shares && specific.is_none();
        let (bars_pool, pool_from) = specific
            .or_else(|| bars_follow_shell.then(scheme::bar_count).flatten().map(|n| (n, "shell")))
            .unwrap_or((config.bars.amount, "config"));
        let (bar_count, bars_from) = match (own, shares) {
            (0, _) => (bars_pool, pool_from.to_owned()),
            (own, false) => (own, "paths".to_owned()),
            (own, true) => (own.saturating_add(bars_pool), format!("paths and {pool_from}")),
        };
        // Clamped, not asserted: one bad per-wallpaper value must not take the
        // visualiser down
        let stereo = config.general.channels.as_deref() != Some("mono");
        let (drawn, cava_bars) = cava_bar_counts(bar_count, stereo);
        if drawn != bar_count {
            let out = if stereo { "stereo" } else { "mono" };
            say!("bar count {bar_count} from {bars_from} is outside what cava's {out} output allows, using {drawn}");
        }
        let bar_count = drawn;
        // A curve is authored against ONE wallpaper. If the current one has no
        // entry, fall back to bars rather than draw a ridge traced from a
        // different image - which is the whole point of keying them
        let mode = if configured_mode == Mode::Curve && active_curve.is_none() { Mode::Bars } else { configured_mode };
        // The wallpaper's own palette wins over [colors], and each curve path may
        // carry one more. Ordered once and kept: a live re-resolve reuses these
        // exact Vecs rather than walking a HashMap again, which would be free to
        // hand back a different order and silently reshuffle the gradient
        let wallpaper_file = || format!("wallpapers/{}.toml", curve_key.as_deref().unwrap_or_default());
        let own_palette = usable_palette(per_wallpaper.as_ref().and_then(|w| w.colors.as_ref()), &wallpaper_file());
        let palette_from = if own_palette.is_some() { "wallpaper" } else { "config" };
        let mut palettes = vec![own_palette.unwrap_or_else(|| ordered_stops(&config.colors))];
        if palettes[0].is_empty() {
            fatal!("{}: [colors] needs at least one stop to build a gradient from", config_path.display());
        }
        let (mut curve_paths, mut occluders, mut common_mask) = (Vec::new(), Vec::new(), 0u16);
        let (mut curve_fit, mut curve_image) = (FitMode::default(), None);
        if let Some(cfg) = active_curve.filter(|_| mode == Mode::Curve) {
            // Every path resolved up front, each with its own geometry, the bits
            // of the occluders that cut it and its palette: the shader never
            // learns that paths exist
            let occlusion = cfg.occlusion();
            let point = |p: &Vec<f32>| curve::Control::at(p[0], p[1]);
            occluders = occlusion
                .shapes
                .iter()
                .map(|(pts, shape)| curve::Occluder {
                    points: pts.iter().filter(|p| config::usable_point(p)).map(point).collect(),
                    closed: *shape == OccluderShape::Closed,
                })
                .collect();
            curve_paths = cfg
                .paths()
                .iter()
                .zip(occlusion.masks.iter().copied())
                .enumerate()
                .map(|(i, (path, mask))| {
                    let own = path.is_drawn().then(|| usable_palette(path.colors.as_ref(), &format!("{} path {}", wallpaper_file(), i + 1))).flatten();
                    let palette = own.map_or(0, |p| {
                        palettes.push(p);
                        (palettes.len() - 1) as u16
                    });
                    curve::PathSpec::from_config(path, cfg, mask, palette)
                })
                .collect();
            // The occluders every bar tests. Only those may stop the surface
            // short: one that a single path ignores cannot
            common_mask = curve_paths.iter().filter(|p| p.controls.len() >= 2).fold(u16::MAX, |m, p| m & p.mask);
            if curve_paths.iter().all(|p| p.controls.len() < 2) {
                common_mask = 0;
            }
            curve_fit = cfg.fit.unwrap_or_default();
            curve_image = wallpaper.and_then(|(_, size)| *size);
            if curve_image.is_none() && debug_enabled() {
                say!("wallpaper size unreadable, treating it as output-shaped");
            }
        }
        let path_palettes = palettes.len() > 1;
        let palette_slots = config::palette_slots(&palettes.iter().map(Vec::len).collect::<Vec<_>>());
        let circle = geometry::CircleGeom::from_config(circle_config);
        // Rounding and the reveal are compiled in only when used, so a config
        // without them runs the exact shaders it always did
        let radius = bars_config.radius.unwrap_or(0.0).clamp(0.0, 0.5);
        let round = radius > 0.0 && mode != Mode::Circle;
        let reveal_mix = bars_config.reveal.unwrap_or(0.0).clamp(0.0, 1.0);
        let reveal_path = curve_key.as_deref().map(|key| config_dir.join("wallpapers").join(format!("{key}.reveal.qoi")));
        let reveal_image = reveal_path
            .as_ref()
            .filter(|_| reveal_mix > 0.0)
            .and_then(|p| fs::read(p).ok())
            .and_then(|bytes| cavawall::wallpaper::qoi::decode(&bytes));
        if reveal_mix > 0.0 && reveal_image.is_none() {
            say!("reveal is set but wallpapers/<key>.reveal.qoi will not read; drawing the gradient");
        }
        // Styles likewise: each is a variant, compiled in only when set
        let mirror = bars_config.mirror.unwrap_or(false) && mode != Mode::Circle;
        let blocks = bars_config.blocks.unwrap_or(0).min(256);
        let along_row = bars_config.gradient == Some(GradientAxis::Row);
        let pulse = bars_config.reveal_pulse.unwrap_or(false) && reveal_image.is_some();
        // Finishes that would do nothing per pixel at their defaults are left
        // out: a matte of 0, an opacity of 1, an alpha ramp from 1 to 1, and an
        // occluder test on a curve with no occluders
        let matte = bars_config.matte.unwrap_or(0.0).clamp(0.0, 1.0);
        let opacity = bars_config.opacity.unwrap_or(1.0).clamp(0.0, 1.0);
        let ramp = mode != Mode::Bars && !(circle.inner_alpha >= 1.0 && circle.outer_alpha >= 1.0);
        let mut defines = String::new();
        for (on, name) in [
            (round, "ROUND"),
            (reveal_image.is_some(), "REVEAL"),
            (mirror, "MIRROR"),
            (blocks > 0, "BLOCKS"),
            (along_row, "GRADIENT_ROW"),
            (pulse, "REVEAL_PULSE"),
            (matte > 0.0, "MATTE"),
            (opacity < 1.0, "OPACITY"),
            (ramp, "RAMP"),
            (!occluders.is_empty(), "OCCLUDE"),
            (path_palettes, "PATH_PALETTES"),
        ] {
            if on {
                defines.push_str("#define ");
                defines.push_str(name);
                defines.push('\n');
            }
        }
        // Followed only when some stop takes a role from it: a new scheme moves
        // no other
        let follow_colors = config.scheme.as_ref().and_then(|s| s.colors).unwrap_or(false) && palettes.iter().flatten().any(ConfigColor::has_role);
        let rgba: Vec<Vec<[f32; 4]>> = {
            let live = if follow_colors { scheme::colours() } else { None };
            palettes.iter().map(|p| resolve_stops(p, live.as_ref())).collect()
        };
        debug_palette(if follow_colors { "initial (live)" } else { "initial (static)" }, &rgba[0]);
        if path_palettes && debug_enabled() {
            say!("{} paths draw in palettes of their own", palettes.len() - 1);
        }
        let (bar_width, bar_stride) = geometry::bar_geometry(bar_count, bars_config.gap);
        let bars_at = BarPlacement::from_config(&bars_config);
        let damage_shape = DamageShape { down: bars_at.down, mirror, radius: if round { radius } else { 0.0 }, whole_bar: pulse };

        let mut uniforms = Vec::new();
        let mut put = |name, value| uniforms.push(Uniform::new(name, value));
        match mode {
            // Bar geometry is a pair of constants, not a buffer of coordinates
            Mode::Bars => {
                put(c"BarWidth", Value::Float(bar_width));
                put(c"Stride", Value::Float(bar_stride));
                put(c"Grow", Value::Float(if bars_at.down { -1.0 } else { 1.0 }));
            }
            Mode::Curve => {
                put(c"InnerAlpha", Value::Float(circle.inner_alpha));
                put(c"OuterAlpha", Value::Float(circle.outer_alpha));
                // The occluder mask: curve bars sample unit 0 whatever happens
                put(c"Occluders", Value::Int(0));
            }
            Mode::Circle => {
                // A slot is one bar plus one gap, and the circle closes, so
                // there are as many gaps as bars - not bars - 1 as on a line
                let step = std::f32::consts::TAU / bar_count as f32;
                put(c"AngleStep", Value::Float(step));
                put(c"AngularHalf", Value::Float(step / (1.0 + bars_config.gap) * 0.5));
                put(c"InnerRadius", Value::Float(circle.inner_radius));
                put(c"RadialSpan", Value::Float(1.0 - circle.inner_radius));
                put(c"InnerAlpha", Value::Float(circle.inner_alpha));
                put(c"OuterAlpha", Value::Float(circle.outer_alpha));
            }
        }
        if round {
            put(c"Radius", Value::Float(radius));
        }
        if blocks > 0 {
            put(c"Blocks", Value::Float(blocks as f32));
        }
        if along_row {
            put(c"InvCount", Value::Float(1.0 / bar_count as f32));
        }
        if reveal_image.is_some() {
            // Unit 1; unit 0 is the occluder mask's
            put(c"Reveal", Value::Int(1));
            put(c"RevealMix", Value::Float(reveal_mix));
        }
        put(c"MatteColor", Value::Vec3(palette_mean(&rgba[0])));
        put(c"Matte", Value::Float(matte));
        put(c"Opacity", Value::Float(opacity));

        Some(Self {
            key: curve_key,
            own_settings,
            mode,
            bar_count,
            bars_from,
            bars_pool,
            bars_follow_shell,
            framerate,
            framerate_from,
            cava_bars,
            row: 0,
            bar_width,
            bar_stride,
            bars_at,
            damage_shape,
            circle,
            curve_paths: curve_paths.into_boxed_slice(),
            occluders: occluders.into_boxed_slice(),
            common_mask,
            curve_fit,
            curve_image,
            gradient: gradient_buffer(&rgba),
            palettes: palettes.into_boxed_slice(),
            palette_slots: palette_slots.into_boxed_slice(),
            palette_from,
            follow_colors,
            reveal: reveal_path
                .zip(reveal_image)
                .map(|(path, img)| Reveal { path, size: (img.width, img.height), pixels: Some(img) }),
            defines,
            uniforms,
            es_sources: None,
            frame: vec![0u16; bar_count as usize].into_boxed_slice(),
            gl: None,
        })
    }

    /// The program's sources rewritten for the plugin's GLES context
    pub fn plugin_sources(&mut self) {
        let (vertex, fragment) = program::sources(self.mode);
        self.es_sources = Some((plugin::es_source(vertex, &self.defines, true), plugin::es_source(fragment, &self.defines, false)));
    }

    /// Re-resolve the palettes against `live`, and with them the matte tone,
    /// which is the main palette's mean
    pub fn recolour(&mut self, live: &std::collections::HashMap<String, String>) {
        let rgba: Vec<Vec<[f32; 4]>> = self.palettes.iter().map(|p| resolve_stops(p, Some(live))).collect();
        debug_palette("reloaded", &rgba[0]);
        self.gradient = gradient_buffer(&rgba);
        let mean = palette_mean(&rgba[0]);
        if let Some(u) = self.uniforms.iter_mut().find(|u| u.name == c"MatteColor") {
            u.value = Value::Vec3(mean);
        }
    }

    /// How this wallpaper's coordinates land on an output of this size
    ///
    /// Without a readable image size there is nothing to crop against, so the
    /// image is taken as already output-shaped
    pub fn fit_for(&self, out: (u32, u32)) -> curve::Fit {
        match (self.curve_fit, self.curve_image) {
            (FitMode::Cover, Some(image)) => curve::Fit::cover(image, out),
            _ => curve::Fit::STRETCH,
        }
    }

    /// Compile the program and make the buffers and textures every view of
    /// this look reads
    ///
    /// # Safety
    /// A GL context is current
    pub unsafe fn build_gl(&mut self) {
        let program = program::build(self.mode, &self.defines);
        let (mut gradient_ssbo, mut reveal_texture) = (0, 0);
        // SAFETY: the caller guarantees the context; every name used here is
        // made here
        unsafe {
            gl::GenBuffers(1, &raw mut gradient_ssbo);
            upload_storage(gradient_ssbo, 0, &self.gradient);
            gl::UseProgram(program);
            for u in &self.uniforms {
                scene::set(program, u);
            }
            if let Some(img) = self.reveal.as_mut().and_then(Reveal::take_pixels) {
                // Filtered, since the image is scaled onto the output; clamped,
                // so the crop never wraps. The pixels are freed once GL has them
                gl::GenTextures(1, &raw mut reveal_texture);
                gl::ActiveTexture(gl::TEXTURE1);
                gl::BindTexture(gl::TEXTURE_2D, reveal_texture);
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::LINEAR as i32);
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::LINEAR as i32);
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as i32);
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as i32);
                gl::TexImage2D(
                    gl::TEXTURE_2D,
                    0,
                    gl::RGBA8 as i32,
                    img.width as GLsizei,
                    img.height as GLsizei,
                    0,
                    gl::RGBA,
                    gl::UNSIGNED_BYTE,
                    img.rgba.as_ptr().cast(),
                );
                gl::ActiveTexture(gl::TEXTURE0);
            }
        }
        self.gl = Some(LookGl { program, gradient_ssbo, reveal_texture });
    }

    /// Bind what every view of this look shares: the program, the gradient
    /// and the reveal image
    ///
    /// # Safety
    /// A GL context is current and `build_gl` has run
    pub unsafe fn bind(&self) {
        let Some(gl) = &self.gl else { return };
        // SAFETY: the caller guarantees the context; the names are live
        unsafe {
            gl::UseProgram(gl.program);
            gl::BindBufferBase(gl::SHADER_STORAGE_BUFFER, 0, gl.gradient_ssbo);
            if gl.reveal_texture != 0 {
                gl::ActiveTexture(gl::TEXTURE1);
                gl::BindTexture(gl::TEXTURE_2D, gl.reveal_texture);
                gl::ActiveTexture(gl::TEXTURE0);
            }
        }
    }

    /// Upload the gradient and the matte tone after `recolour`
    ///
    /// # Safety
    /// A GL context is current
    pub unsafe fn upload_colours(&self) {
        let Some(gl) = &self.gl else { return };
        // SAFETY: the caller guarantees the context; the names are live
        unsafe {
            upload_storage(gl.gradient_ssbo, 0, &self.gradient);
            gl::UseProgram(gl.program);
            if let Some(u) = self.uniforms.iter().find(|u| u.name == c"MatteColor") {
                scene::set(gl.program, u);
            }
        }
    }

    /// The textures and buffers a scene of this look carries, beside its
    /// views' own: the gradient, and the reveal image read again
    pub fn reveal_pixels(&mut self) -> Option<cavawall::wallpaper::qoi::Image> {
        self.reveal.as_mut().and_then(Reveal::take_pixels)
    }
}

/// Fill storage buffer `buffer` and bind it at `binding`
///
/// # Safety
/// A GL context is current and `buffer` is a live buffer name
pub unsafe fn upload_storage(buffer: u32, binding: u32, data: &[u8]) {
    // SAFETY: the caller guarantees the context and the name; `data` is read
    // for its own length
    unsafe {
        gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, buffer);
        gl::BufferData(gl::SHADER_STORAGE_BUFFER, data.len() as GLsizeiptr, data.as_ptr().cast(), gl::STATIC_DRAW);
        gl::BindBufferBase(gl::SHADER_STORAGE_BUFFER, binding, buffer);
        gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, 0);
    }
}
