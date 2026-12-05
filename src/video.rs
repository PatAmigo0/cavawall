//! Wallpapers that are not still images: a video's size and one frame of
//! it, through ffprobe and ffmpeg. Optional tools: without them a video is
//! taken as output-shaped and the editor says what is missing

use std::path::Path;
use std::process::{Command, Stdio};

/// Pixel size of the first video stream, or of any picture ffmpeg reads
#[must_use]
pub fn size(path: &Path) -> Option<(u32, u32)> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0:s=x"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_size(&String::from_utf8_lossy(&out.stdout))
}

/// ffprobe's `1920x1080`, ignoring a trailing separator some versions print
fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.trim().trim_end_matches('x').split_once('x')?;
    let size = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

/// One frame as PNG: a second in, past a fade in from black, or the first
/// frame of anything shorter
///
/// # Errors
/// ffmpeg is missing, or reads no frame from the file
pub fn still(path: &Path) -> Result<Vec<u8>, String> {
    let mut why = String::new();
    for at in ["1", "0"] {
        let out = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-ss", at, "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-f", "image2pipe", "-c:v", "png", "-"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run ffmpeg ({e}); install it to edit a video wallpaper"))?;
        if out.status.success() && !out.stdout.is_empty() {
            return Ok(out.stdout);
        }
        String::from_utf8_lossy(&out.stderr).trim().clone_into(&mut why);
    }
    Err(format!("ffmpeg found no frame in {}{}", path.display(), if why.is_empty() { String::new() } else { format!(": {why}") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffprobe_sizes_parse() {
        assert_eq!(parse_size("1920x1080\n"), Some((1920, 1080)));
        assert_eq!(parse_size("3840x2160x\n"), Some((3840, 2160)), "a trailing separator");
        assert_eq!(parse_size("0x0\n"), None);
        assert_eq!(parse_size(""), None);
    }

    /// A short clip made on the spot: its size, and a frame that is a PNG.
    /// Skipped where ffmpeg is not installed
    #[test]
    fn a_video_gives_its_size_and_a_frame() {
        let dir = std::env::temp_dir().join(format!("cavawall-video-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=10:duration=0.5"])
            .arg(&clip)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("no ffmpeg; skipped");
            return;
        }
        assert_eq!(size(&clip), Some((320, 180)));
        let png = still(&clip).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "half a second long: the first frame");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
