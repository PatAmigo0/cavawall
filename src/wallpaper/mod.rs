//! Which image is on screen, from whichever tool put it there
//!
//! cavawall keeps settings per wallpaper, so it has to know the current one.
//! Each source is read on demand and, where the tool writes a file, watched
//! by the same inotify instance as the palette: no polling. A tool that
//! writes nothing is read through `command`, with `cavawall refresh` from the
//! script that changed it

mod file;
pub mod qoi;
pub mod video;

pub use file::{content_key, describe, size};

use crate::config::WallpaperSource;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

enum Source {
    /// A file holding the path, one line: Caelestia's path.txt, or any
    File(PathBuf),
    /// `swww query`, watched through swww's cache directory
    Swww,
    /// waypaper's config.ini, `wallpaper = <path>`
    Waypaper(PathBuf),
    Command(Vec<String>),
}

static SOURCE: OnceLock<Source> = OnceLock::new();

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_default(PathBuf::from)
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var).map_or_else(|| home().join(fallback), PathBuf::from)
}

/// `~/` expanded against home; anything else as written
pub fn expand(p: &str) -> PathBuf {
    p.strip_prefix("~/").map_or_else(|| PathBuf::from(p), |rest| home().join(rest))
}

/// Adopt the config's `[wallpaper]`. Once, before anything asks; an unknown
/// source says so and falls back to Caelestia's file
pub fn configure(cfg: Option<&WallpaperSource>) {
    let caelestia = || Source::File(xdg("XDG_STATE_HOME", ".local/state").join("caelestia/wallpaper/path.txt"));
    let src = match cfg.and_then(|c| c.source.as_deref()).unwrap_or("caelestia") {
        "caelestia" => caelestia(),
        "swww" => Source::Swww,
        "waypaper" => Source::Waypaper(
            cfg.and_then(|c| c.path.as_deref())
                .map_or_else(|| xdg("XDG_CONFIG_HOME", ".config").join("waypaper/config.ini"), expand),
        ),
        "file" => {
            if let Some(p) = cfg.and_then(|c| c.path.as_deref()) {
                Source::File(expand(p))
            } else {
                eprintln!("cavawall: [wallpaper] source = \"file\" needs a path; using Caelestia's");
                caelestia()
            }
        }
        "command" => {
            if let Some(c) = cfg.and_then(|c| c.command.clone()).filter(|c| !c.is_empty()) {
                Source::Command(c)
            } else {
                eprintln!("cavawall: [wallpaper] source = \"command\" needs a command; using Caelestia's");
                caelestia()
            }
        }
        other => {
            eprintln!("cavawall: unknown [wallpaper] source {other:?}; using Caelestia's");
            caelestia()
        }
    };
    let _ = SOURCE.set(src);
}

fn source() -> &'static Source {
    SOURCE.get_or_init(|| {
        Source::File(xdg("XDG_STATE_HOME", ".local/state").join("caelestia/wallpaper/path.txt"))
    })
}

fn first_line(text: &str) -> Option<PathBuf> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(expand(line))
}

/// How long a tool may take: this runs on the visualiser's own loop, which a
/// hung tool would stall
const TOOL_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A tool's output, or None if it fails or outlasts `TOOL_LIMIT`
fn run(program: &str, args: &[String]) -> Option<String> {
    let mut child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let out = collect(&mut child);
    if out.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    out
}

/// The output of a tool that exits well, read while it runs: a full pipe
/// would block it until the limit
fn collect(child: &mut std::process::Child) -> Option<String> {
    use std::io::Read as _;
    let mut stdout = child.stdout.take()?;
    if !set_nonblocking(&stdout) {
        return None;
    }
    let mut out = Vec::new();
    let start = std::time::Instant::now();
    loop {
        if stdout.read_to_end(&mut out).is_err_and(|e| e.kind() != std::io::ErrorKind::WouldBlock) {
            return None;
        }
        match child.try_wait().ok()? {
            Some(status) => {
                let _ = stdout.read_to_end(&mut out);
                return status.success().then(|| String::from_utf8_lossy(&out).into_owned());
            }
            None if start.elapsed() < TOOL_LIMIT => std::thread::sleep(std::time::Duration::from_millis(5)),
            None => return None,
        }
    }
}

/// Reads that return WouldBlock on an empty pipe instead of waiting on it
fn set_nonblocking(pipe: &impl std::os::fd::AsRawFd) -> bool {
    let fd = pipe.as_raw_fd();
    // SAFETY: fcntl on a descriptor the borrow keeps open, with no memory passed
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

/// The current wallpaper, if the source can say
#[must_use]
pub fn current() -> Option<PathBuf> {
    match source() {
        Source::File(p) => first_line(&std::fs::read_to_string(p).ok()?),
        // "eDP-1: 1920x1080, scale: 1, currently displaying: image: /path"
        Source::Swww => parse_swww(&run("swww", &["query".into()])?),
        Source::Waypaper(ini) => parse_waypaper(&std::fs::read_to_string(ini).ok()?),
        Source::Command(c) => first_line(&run(&c[0], &c[1..])?),
    }
}

/// What to watch for changes: a directory and, when only one file in it
/// matters, that file's name. None for a command, which is refreshed by hand
#[must_use]
pub fn watch_target() -> Option<(PathBuf, Option<String>)> {
    let split = |p: &Path| Some((p.parent()?.to_path_buf(), Some(p.file_name()?.to_string_lossy().into_owned())));
    match source() {
        Source::File(p) | Source::Waypaper(p) => split(p),
        Source::Swww => Some((xdg("XDG_CACHE_HOME", ".cache").join("swww"), None)),
        Source::Command(_) => None,
    }
}

/// What each output shows, from one read of the source
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Shown {
    /// What an output the source does not name shows: its only image, or
    /// the one it gives every monitor
    pub fallback: Option<PathBuf>,
    pub named: Vec<(String, PathBuf)>,
}

impl Shown {
    /// The wallpaper on `output`
    #[must_use]
    pub fn on(&self, output: &str) -> Option<&Path> {
        self.named.iter().find(|(n, _)| n == output).map(|(_, p)| p.as_path()).or(self.fallback.as_deref())
    }
}

/// Every output's wallpaper. Caelestia, a file and a command name one image
/// for every monitor; swww and waypaper can name one per monitor
#[must_use]
pub fn shown() -> Shown {
    match source() {
        Source::Swww => run("swww", &["query".into()]).map_or_default(|out| parse_swww_outputs(&out)),
        Source::Waypaper(ini) => std::fs::read_to_string(ini).map_or_default(|t| parse_waypaper_outputs(&t)),
        Source::File(_) | Source::Command(_) => Shown { fallback: current(), named: Vec::new() },
    }
}

/// Each line of `swww query` with an image, by output:
/// "eDP-1: 1920x1080, scale: 1, currently displaying: image: /path"
#[must_use]
pub fn parse_swww_outputs(out: &str) -> Shown {
    let mut shown = Shown::default();
    for line in out.lines() {
        let Some((head, path)) = line.split_once("image: ") else { continue };
        let path = expand(path.trim());
        let name = head.trim_start_matches(|c: char| c == ':' || c.is_whitespace()).split(':').next().unwrap_or("").trim();
        shown.fallback.get_or_insert_with(|| path.clone());
        if !name.is_empty() {
            shown.named.push((name.to_owned(), path));
        }
    }
    shown
}

/// The first image in `swww query`'s output
#[must_use]
pub fn parse_swww(out: &str) -> Option<PathBuf> {
    parse_swww_outputs(out).fallback
}

/// waypaper's `monitors` and `wallpaper` lists, paired in order: one entry a
/// line as waypaper writes them, or comma separated as it once did. `All`
/// gives every monitor that wallpaper
#[must_use]
pub fn parse_waypaper_outputs(ini: &str) -> Shown {
    let list = |key: &str| -> Vec<String> {
        let mut values = Vec::new();
        let mut inside = false;
        for line in ini.lines() {
            let continues = line.starts_with([' ', '\t']) && !line.trim().is_empty();
            if continues && inside {
                values.push(line.trim().to_owned());
                continue;
            }
            inside = false;
            if let Some((k, v)) = line.split_once('=')
                && k.trim() == key
            {
                inside = true;
                values.push(v.trim().to_owned());
            }
        }
        values.iter().flat_map(|v| v.split(',')).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned).collect()
    };
    let papers: Vec<PathBuf> = list("wallpaper").iter().map(|p| expand(p)).collect();
    let mut shown = Shown { fallback: papers.first().cloned(), named: Vec::new() };
    for (monitor, paper) in list("monitors").into_iter().zip(&papers) {
        if monitor == "All" {
            shown.fallback = Some(paper.clone());
        } else {
            shown.named.push((monitor, paper.clone()));
        }
    }
    shown
}

/// waypaper's wallpaper; with several monitors listed, the first
#[must_use]
pub fn parse_waypaper(ini: &str) -> Option<PathBuf> {
    parse_waypaper_outputs(ini).fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    /// More than a pipe holds arrives whole instead of blocking the tool
    #[test]
    fn a_tool_that_writes_a_lot_is_read_whole() {
        let out = run("sh", &["-c".to_owned(), "yes | head -c 200000".to_owned()]);
        assert_eq!(out.map(|s| s.len()), Some(200_000));
    }

    #[test]
    fn a_tool_that_hangs_is_given_up_on() {
        let start = std::time::Instant::now();
        assert_eq!(run("sleep", &["10".to_owned()]), None);
        assert!(start.elapsed() < std::time::Duration::from_secs(4), "the limit holds");
        assert_eq!(run("echo", &["/w/a.png".to_owned()]).as_deref(), Some("/w/a.png\n"));
    }

    #[test]
    fn swww_names_the_image() {
        let out = "eDP-1: 1920x1080, scale: 1, currently displaying: image: /w/a b.png\nDP-1: 2560x1440, scale: 1, currently displaying: color: 000000\n";
        assert_eq!(parse_swww(out), Some(PathBuf::from("/w/a b.png")));
        assert_eq!(parse_swww("DP-1: currently displaying: color: 000000"), None);
    }

    #[test]
    fn swww_names_each_output_s_image() {
        let out = "eDP-1: 1920x1080, scale: 1, currently displaying: image: /w/a.png\nDP-1: 2560x1440, scale: 1, currently displaying: image: /w/b.png\nHDMI-A-1: 1920x1080, scale: 1, currently displaying: color: 000000\n";
        let shown = parse_swww_outputs(out);
        assert_eq!(shown.on("eDP-1"), Some(Path::new("/w/a.png")));
        assert_eq!(shown.on("DP-1"), Some(Path::new("/w/b.png")));
        assert_eq!(shown.on("HDMI-A-1"), Some(Path::new("/w/a.png")), "a colour shows no image; the first stands in");
    }

    #[test]
    fn waypaper_pairs_monitors_with_wallpapers() {
        let lines = "[Settings]\nfolder = ~/Pictures\nmonitors = eDP-1\n\tHDMI-A-1\nwallpaper = /w/one.jpg\n\t/w/two.jpg\nbackend = swww\n";
        let shown = parse_waypaper_outputs(lines);
        assert_eq!(shown.on("eDP-1"), Some(Path::new("/w/one.jpg")));
        assert_eq!(shown.on("HDMI-A-1"), Some(Path::new("/w/two.jpg")));
        assert_eq!(shown.on("DP-3"), Some(Path::new("/w/one.jpg")), "an unlisted monitor: the first");
        let all = parse_waypaper_outputs("[Settings]\nmonitors = All\nwallpaper = /w/every.jpg\n");
        assert_eq!(all.on("anything"), Some(Path::new("/w/every.jpg")));
        assert_eq!(all.named.len(), 0, "every monitor, none by name");
    }

    #[test]
    fn waypaper_reads_its_wallpaper_key() {
        let ini = "[Settings]\nfolder = ~/Pictures\nwallpaper = /w/one.jpg,/w/two.jpg\nbackend = swww\n";
        assert_eq!(parse_waypaper(ini), Some(PathBuf::from("/w/one.jpg")));
    }
}
