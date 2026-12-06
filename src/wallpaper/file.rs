//! What a wallpaper file is: its content key and its pixel size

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

/// A wallpaper's key and its `size`, from one open of the file
#[must_use]
pub fn describe(path: &std::path::Path) -> Option<(String, Option<(u32, u32)>)> {
    let mut file = std::fs::File::open(path).ok()?;
    let head = read_head(&mut file)?;
    let key = key_from(&mut file, fnv1a_from(FNV_START, &head))?;
    Some((key, head_size(&head, file).or_else(|| super::video::size(path))))
}

/// A wallpaper's pixel size: an image's from its header, anything else's,
/// a video above all, from ffprobe. None is taken as output-shaped
#[must_use]
pub fn size(path: &std::path::Path) -> Option<(u32, u32)> {
    image_size(path).or_else(|| super::video::size(path))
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

#[cfg(test)]
#[allow(clippy::decimal_bitwise_operands, reason = "headers pack image sizes, which read as decimal")]
mod tests {
    use super::*;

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
