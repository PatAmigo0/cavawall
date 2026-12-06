//! Colours: stops as configured, resolved against the live scheme, and
//! packed into the buffer the shaders index

use super::*;

/// Gradient stops in order, base to tip: a wallpaper's own palette, or a
/// curve path's
///
/// Written as an array, or as a table keyed like `[colors]` and ordered the
/// same way, by the number its keys end in. Always written back as an array
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Palette(pub Vec<ConfigColor>);

impl Serialize for Palette {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for Palette {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            List(Vec<ConfigColor>),
            Keyed(HashMap<String, ConfigColor>),
        }
        Ok(Self(match Written::deserialize(d)? {
            Written::List(stops) => stops,
            Written::Keyed(keyed) => into_ordered_stops(keyed),
        }))
    }
}

/// The mean of a palette, which is the tone a matte finish flattens toward
///
/// Its own mean rather than a fixed grey, so flattening a warm palette gives a
/// warm flat and the setting cannot introduce a colour that is not already in
/// the scheme. Weighted by nothing: the stops are the palette, evenly
#[must_use]
pub fn palette_mean(rgba: &[[f32; 4]]) -> [f32; 3] {
    if rgba.is_empty() {
        return [0.0; 3];
    }
    let n = rgba.len() as f32;
    let mut mean = [0.0f32; 3];
    for c in rgba {
        for (m, v) in mean.iter_mut().zip(&c[..3]) {
            *m += v / n;
        }
    }
    mean
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum ConfigColor {
    Simple(String),
    Complex(HexColorConfig),
}

impl ConfigColor {
    #[must_use]
    pub fn hex(&self) -> &str {
        match self {
            Self::Simple(hex) => hex,
            Self::Complex(c) => &c.hex,
        }
    }

    /// Takes its colour from the live palette when one is followed
    #[must_use]
    pub const fn has_role(&self) -> bool {
        matches!(self, Self::Complex(HexColorConfig { role: Some(_), .. }))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HexColorConfig {
    pub hex: String,
    pub alpha: Option<f32>,
    /// Name of a scheme role (`yellow`, `peach`, `mauve`, ...) to
    /// take this stop's colour from when `[scheme] colors` is on. `hex` stays
    /// the fallback, so the palette in this file is still a complete, valid
    /// gradient on a machine with no scheme source at all
    pub role: Option<String>,
}

/// Parse a colour from the config file, where a bad value is a startup error
/// rather than something to survive: this file does not change under us
///
/// # Panics
///
/// If `hex` is not six hex digits, optionally prefixed with `#`.
#[must_use]
pub fn color_from_hex(hex: &str, a: f32) -> [f32; 4] {
    match try_color_from_hex(hex, a) {
        Some(rgba) => rgba,
        None => panic!("invalid colour {hex:?}: expected #rrggbb"),
    }
}

#[must_use]
pub fn array_from_config_color(color: &ConfigColor) -> [f32; 4] {
    match color {
        ConfigColor::Simple(hex) => color_from_hex(hex, 1.0),
        ConfigColor::Complex(color) => color_from_hex(&color.hex, color.alpha.unwrap_or(1.0)),
    }
}

/// Try to parse `#rrggbb`, or bare `rrggbb` as a scheme file writes it
///
/// Fallible where `color_from_hex` panics, because this one runs on live input:
/// the scheme is re-read while the visualiser is running, and a truncated or
/// half-written file must not take the process down mid-song
#[must_use]
pub fn try_color_from_hex(hex: &str, a: f32) -> Option<[f32; 4]> {
    // The slice pattern is the length check, and decoding nibbles directly
    // replaces three `from_str_radix` calls over re-sliced `&str`s
    let &[r1, r0, g1, g0, b1, b0] = hex.strip_prefix('#').unwrap_or(hex).as_bytes() else {
        return None;
    };
    let byte = |hi: u8, lo: u8| Some(f32::from((hex_nibble(hi)? << 4) | hex_nibble(lo)?) / 255.0);
    Some([byte(r1, r0)?, byte(g1, g0)?, byte(b1, b0)?, a])
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The `[colors]` stops in gradient order
///
/// The shader treats the SSBO as an ordered ramp - it mixes stop `i` into
/// `i + 1` down the surface - but the section deserialises into a HashMap,
/// whose iteration order is arbitrary and randomised per process
///
/// Ordered on the key's trailing number where it has one, so this handles both
/// naming styles in use - `c1..c8` and `gradient_color_1..8` - and
/// puts c10 after c9 rather than after c1, which a plain string sort would not.
/// A key with no trailing digits keeps a stable place at the end, sorted by
/// name: losing a stop silently is worse than giving it an arbitrary position
#[must_use]
pub fn ordered_stops(colors: &HashMap<String, ConfigColor>) -> Vec<ConfigColor> {
    // Sorts on borrowed keys, cloning only the colours that reach the result
    let mut stops: Vec<(&str, &ConfigColor)> = colors.iter().map(|(k, v)| (k.as_str(), v)).collect();
    // Unstable is free: map keys are unique, so there are no ties to preserve,
    // and it skips `sort_by`'s scratch allocation
    stops.sort_unstable_by(|a, b| stop_order(a.0).cmp(&stop_order(b.0)));
    stops.into_iter().map(|(_, v)| v.clone()).collect()
}

/// `ordered_stops` for a table already owned, moving the colours out
#[must_use]
pub fn into_ordered_stops(colors: HashMap<String, ConfigColor>) -> Vec<ConfigColor> {
    let mut stops: Vec<(String, ConfigColor)> = colors.into_iter().collect();
    stops.sort_unstable_by(|a, b| stop_order(&a.0).cmp(&stop_order(&b.0)));
    stops.into_iter().map(|(_, v)| v).collect()
}

/// Where a stop's key sorts: numbered keys by their number, then the rest by name
fn stop_order(k: &str) -> (bool, u64, &str) {
    let digits = k.trim_end_matches(|c: char| !c.is_ascii_digit());
    // Counted in bytes: the run is ASCII digits, so the count is also a
    // valid byte index
    let start = digits.len() - digits.bytes().rev().take_while(u8::is_ascii_digit).count();
    let n = digits[start..].parse().ok();
    (n.is_none(), n.unwrap_or(0), k)
}

/// Resolve ordered stops to RGBA, routing each through the live scheme when one
/// is supplied and the stop names a role it carries
///
/// Every fallback lands on the stop's own `hex`: no scheme, no role on this
/// stop, a role the scheme lacks, or a value that will not parse. The static
/// palette is therefore always the floor, never a hole
#[must_use]
pub fn resolve_stops(
    stops: &[ConfigColor],
    scheme: Option<&HashMap<String, String>>,
) -> Vec<[f32; 4]> {
    stops
        .iter()
        .map(|stop| live_colour(stop, scheme).unwrap_or_else(|| array_from_config_color(stop)))
        .collect()
}

/// The scheme's colour for this stop, if a scheme, a role and a parsable value
/// are all present. `None` is every fallback path rolled into one
fn live_colour(stop: &ConfigColor, scheme: Option<&HashMap<String, String>>) -> Option<[f32; 4]> {
    let ConfigColor::Complex(c) = stop else {
        return None;
    };
    let live = scheme?.get(c.role.as_deref()?)?;
    try_color_from_hex(live, c.alpha.unwrap_or(1.0))
}

/// Where one palette sits among the uploaded stops
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaletteSlot {
    /// Its first stop's index in the shader's `gradient_colors`
    pub first: u32,
    /// Stops as uploaded, a lone configured one counted twice
    pub stops: u32,
}

/// Where each palette lands in `gradient_buffer`: back to back, and with
/// more than one, each followed by its mean
#[must_use]
pub fn palette_slots(configured: &[usize]) -> Vec<PaletteSlot> {
    let mean = u32::from(configured.len() > 1);
    let mut first = 0;
    configured
        .iter()
        .map(|&n| {
            let slot = PaletteSlot { first, stops: uploaded_stops(n) as u32 };
            first += slot.stops + mean;
            slot
        })
        .collect()
}

/// Pack palettes into the std430 layout the shaders declare: an int count,
/// then in what would be padding before the vec4-aligned stops the two
/// numbers every fragment needs - count - 1 as a float, count - 2 as an int -
/// so no fragment converts or subtracts them itself. The header describes the
/// first palette, the only one a single-palette shader reads
///
/// Further palettes are curve paths' own. With them, every palette's stops are
/// followed by its mean, the tone its bars flatten toward under a matte finish
///
/// Shared by the initial upload and every live re-upload; when this layout and
/// the shader's `GradientColors` block disagree the result is silent garbage on
/// screen, so there is exactly one copy of it
#[must_use]
pub fn gradient_buffer<P: AsRef<[[f32; 4]]>>(palettes: &[P]) -> Vec<u8> {
    /// i32 count, f32 span, i32 last pair, one word of padding: the stops'
    /// vec4 alignment
    const HEADER: usize = 16;
    const STOP: usize = std::mem::size_of::<[f32; 4]>();
    let counts: Vec<usize> = palettes.iter().map(|p| p.as_ref().len()).collect();
    let slots = palette_slots(&counts);
    let means = usize::from(palettes.len() > 1);
    let stops = slots.first().map_or(2, |s| s.stops as usize);
    // Sized up front: one allocation for the whole buffer
    let total: usize = slots.iter().map(|s| s.stops as usize + means).sum();
    let mut buf = Vec::with_capacity(HEADER + total * STOP);
    buf.extend_from_slice(&(stops as i32).to_le_bytes());
    buf.extend_from_slice(&((stops - 1) as f32).to_le_bytes());
    buf.extend_from_slice(&(stops as i32 - 2).to_le_bytes());
    buf.extend_from_slice(&[0u8; HEADER - 12]);
    let mut put = |c: &[f32]| c.iter().for_each(|v| buf.extend_from_slice(&v.to_le_bytes()));
    // An empty palette still takes its two stops, transparent, so every slot
    // lands where palette_slots says
    let clear = [[0.0; 4]];
    for rgba in palettes {
        let rgba = Some(rgba.as_ref()).filter(|p| !p.is_empty()).unwrap_or(&clear);
        // A lone stop is written twice. It costs 16 bytes and lets the shader
        // index `size - 2` unconditionally, which is what makes its clamp
        // branchless
        for color in rgba.iter().chain(rgba.last().filter(|_| rgba.len() == 1)) {
            put(color);
        }
        if means == 1 {
            let m = palette_mean(rgba);
            put(&[m[0], m[1], m[2], 1.0]);
        }
    }
    debug_assert_eq!(buf.len(), HEADER + total * STOP);
    buf
}

/// Stops as the GPU sees them: a single configured stop is uploaded twice, so
/// the fragment shader always has a pair to mix between
#[must_use]
pub fn uploaded_stops(configured: usize) -> usize {
    configured.max(2)
}
