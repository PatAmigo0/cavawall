//! The compositor side of cavawall's plugin, for `cavawall plugin`: which
//! compositor the session runs, and for each how the plugin is installed,
//! removed and reported. Hyprland loads plugins; niri has no plugin
//! interface, so there cavawall draws on its own surface
//!
//! Plans are plain data, worked out from where things stand, so the command
//! can print one instead of running it

use std::path::{Path, PathBuf};

/// The plugin's file name, as Hyprland maps it
pub const PLUGIN_FILE: &str = "cavawall.so";
/// What hyprpm calls the plugin, and the repository it comes in
pub const PLUGIN_NAME: &str = "cavawall";

/// A compositor cavawall knows how to set its plugin up on, or knows it cannot
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compositor {
    Hyprland,
    Niri,
}

impl Compositor {
    /// The session's compositor: from the socket variable each one sets, then
    /// from the desktop names
    #[must_use]
    pub fn of_session(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let set = |name| var(name).is_some_and(|v| !v.is_empty());
        if set("HYPRLAND_INSTANCE_SIGNATURE") {
            return Some(Self::Hyprland);
        }
        if set("NIRI_SOCKET") {
            return Some(Self::Niri);
        }
        var("XDG_CURRENT_DESKTOP")?.split(':').find_map(|d| match d.to_ascii_lowercase().as_str() {
            "hyprland" => Some(Self::Hyprland),
            "niri" => Some(Self::Niri),
            _ => None,
        })
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Hyprland => "Hyprland",
            Self::Niri => "niri",
        }
    }

    /// Why this compositor takes no plugin, or None when it takes one
    #[must_use]
    pub const fn unsupported(self) -> Option<&'static str> {
        match self {
            Self::Hyprland => None,
            Self::Niri => Some("niri has no plugin interface; cavawall draws on its own surface there"),
        }
    }
}

/// The plugin's file as Hyprland mapped it, read from its memory map, and
/// whether that file has been replaced on disk since it loaded
#[must_use]
pub fn loaded_file(hyprland: i32) -> Option<(String, bool)> {
    find_mapped(&std::fs::read_to_string(format!("/proc/{hyprland}/maps")).ok()?)
}

/// The plugin's line in a `/proc/<pid>/maps`, whose path is everything from
/// the first slash
#[must_use]
pub fn find_mapped(maps: &str) -> Option<(String, bool)> {
    maps.lines().find_map(|line| {
        let path = &line[line.find('/')?..];
        let file = path.strip_suffix(" (deleted)");
        let name = Path::new(file.unwrap_or(path)).file_name()?;
        (name == PLUGIN_FILE).then(|| (file.unwrap_or(path).to_owned(), file.is_some()))
    })
}

/// The Hyprland process of an instance, from the pid its lock file starts with
#[must_use]
pub fn hyprland_pid(instance_dir: &Path) -> Option<i32> {
    std::fs::read_to_string(instance_dir.join("hyprland.lock")).ok()?.lines().next()?.trim().parse().ok()
}

/// Whether `hyprpm list` has the plugin, and if so whether it is enabled
///
/// The list is a tree drawn with colour codes: a `Plugin <name>` line, then
/// its `enabled: <bool>`
#[must_use]
pub fn hyprpm_enabled(list: &str) -> Option<bool> {
    let plain = strip_colours(list);
    let mut lines = plain.lines();
    lines.find(|l| {
        let mut words = l.split_whitespace().skip_while(|w| *w != "Plugin");
        words.next().is_some() && words.next() == Some(PLUGIN_NAME)
    })?;
    let enabled = lines.find(|l| l.contains("enabled:"))?;
    Some(enabled.split_whitespace().last() == Some("true"))
}

/// Text with its terminal colour sequences taken out
fn strip_colours(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI: ESC [ parameters, ended by a letter
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Where the plugin stands on Hyprland
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HyprState {
    /// The file Hyprland has mapped, and whether it was rebuilt since loading
    pub loaded: Option<(String, bool)>,
    /// Whether the hyprpm binary is installed
    pub hyprpm: bool,
    /// In hyprpm's list, and whether enabled there
    pub listed: Option<bool>,
    /// Where hyprpm keeps the plugin it builds
    pub hyprpm_file: PathBuf,
    /// The commit hyprpm built it from, as its state file says
    pub built: Option<String>,
}

/// The commit in hyprpm's state file for a repository: `hash = '<sha>'`
#[must_use]
pub fn hyprpm_commit(state: &str) -> Option<String> {
    state.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        let v = v.trim().trim_matches(|c| c == '\'' || c == '"');
        (k.trim() == "hash" && !v.is_empty()).then(|| v.to_owned())
    })
}

/// One thing a plan does
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// A command, run as written; `terminal` when it may ask for a password
    Run { argv: Vec<String>, terminal: bool },
    /// Whatever cavawall plugin Hyprland has mapped by then goes. It maps a
    /// file once, so a new build at the same path loads only after the old
    Unload,
    /// The plugin has to be loaded by now. If it is not, loading this file
    /// directly says why: `hyprpm reload` can report a plugin loaded that
    /// Hyprland refused
    Verify(PathBuf),
}

fn run<S: AsRef<str>>(argv: &[S], terminal: bool) -> Step {
    Step::Run { argv: argv.iter().map(|a| a.as_ref().to_owned()).collect(), terminal }
}

impl HyprState {
    /// Where hyprpm puts a plugin for `user`: one folder per repository
    #[must_use]
    pub fn hyprpm_file_for(user: &str) -> PathBuf {
        Path::new("/var/cache/hyprpm").join(user).join(PLUGIN_NAME).join(PLUGIN_FILE)
    }

    /// Install through hyprpm, so the plugin loads again at every login that
    /// runs `hyprpm reload`. Nothing to do once it is added, enabled and
    /// loaded: `reinstall` builds a newer commit
    ///
    /// # Errors
    /// hyprpm is not installed
    pub fn install(&self, repo: &str) -> Result<Vec<Step>, String> {
        if !self.hyprpm {
            return Err("hyprpm is not installed; `cavawall plugin install --build` builds a checkout's plugin and loads it for this session".to_owned());
        }
        let hyprpm_file = self.hyprpm_file.to_string_lossy();
        let current = self.loaded.as_ref().is_some_and(|(file, replaced)| *file == hyprpm_file && !replaced);
        if self.listed == Some(true) && current {
            return Ok(Vec::new());
        }
        let mut steps = Vec::new();
        if self.listed.is_none() {
            steps.push(run(&["hyprpm", "add", repo], true));
        }
        // A checkout's build, or an older one of hyprpm's, goes first
        steps.push(Step::Unload);
        if self.listed != Some(true) {
            steps.push(run(&["hyprpm", "enable", PLUGIN_NAME], true));
        }
        steps.extend([run(&["hyprpm", "reload", "-n"], false), Step::Verify(self.hyprpm_file.clone())]);
        Ok(steps)
    }

    /// Build the repository's newest commit through hyprpm and load it in
    /// place of whatever is loaded. hyprpm builds a repository when it is
    /// added, and `update` rebuilds every repository it has: out and back in
    /// builds this one alone
    ///
    /// # Errors
    /// hyprpm is not installed
    pub fn reinstall(&self, repo: &str) -> Result<Vec<Step>, String> {
        if !self.hyprpm {
            return Err("hyprpm is not installed; `cavawall plugin reinstall --build` builds a checkout's plugin and loads it for this session".to_owned());
        }
        let mut steps = Vec::new();
        if self.listed.is_some() {
            steps.push(run(&["hyprpm", "remove", PLUGIN_NAME], true));
        }
        steps.extend([
            run(&["hyprpm", "add", repo], true),
            Step::Unload,
            run(&["hyprpm", "enable", PLUGIN_NAME], true),
            run(&["hyprpm", "reload", "-n"], false),
            Step::Verify(self.hyprpm_file.clone()),
        ]);
        Ok(steps)
    }

    /// Build a checkout's plugin and load it for this session only
    ///
    /// # Errors
    /// `source` holds no plugin to build
    pub fn install_build(&self, source: &Path) -> Result<Vec<Step>, String> {
        let dir = source.join("hyprland");
        if !dir.join("Makefile").is_file() {
            return Err(format!("no plugin source in {}; --source names a cavawall checkout", source.display()));
        }
        let file = dir.join(PLUGIN_FILE);
        Ok(vec![
            run(&["make", "-C", &dir.to_string_lossy(), "all"], false),
            Step::Unload,
            run(&["hyprctl", "plugin", "load", &file.to_string_lossy()], false),
            Step::Verify(file),
        ])
    }

    /// Unload it now and take it out of hyprpm, whichever applies
    #[must_use]
    pub fn remove(&self) -> Vec<Step> {
        let mut steps = Vec::new();
        if let Some((file, _)) = &self.loaded {
            steps.push(run(&["hyprctl", "plugin", "unload", file], false));
        }
        if self.listed.is_some() {
            steps.push(run(&["hyprpm", "remove", PLUGIN_NAME], true));
        }
        steps
    }

    /// Where it stands, as `key value` lines, and what to do about it
    #[must_use]
    pub fn report(&self) -> Vec<(&'static str, String)> {
        let loaded = match &self.loaded {
            Some((file, true)) => format!("{file} (rebuilt since it loaded; load it again to use the new one)"),
            Some((file, false)) => file.clone(),
            None => "no".to_owned(),
        };
        let hyprpm = match (self.hyprpm, self.listed) {
            (false, _) => "not installed",
            (true, None) => "not added",
            (true, Some(true)) => "added, enabled",
            (true, Some(false)) => "added, disabled",
        };
        let mut lines = vec![("loaded", loaded), ("hyprpm", hyprpm.to_owned())];
        if let Some(hash) = self.built.as_deref().filter(|_| self.listed.is_some()) {
            lines.push(("built", format!("from commit {}; `cavawall plugin reinstall` builds the newest", &hash[..hash.len().min(7)])));
        }
        let hint = match (&self.loaded, self.listed) {
            (None, Some(true)) => Some(format!(
                "enabled but not loaded: `hyprpm reload -n` loads it; if it stays out, `hyprctl plugin load {}` says why, and a version mismatch wants `hyprpm update -f`",
                self.hyprpm_file.display()
            )),
            (None, _) => Some("`cavawall plugin install` adds it through hyprpm".to_owned()),
            (Some((_, true)), _) => Some("`cavawall plugin install` loads the new build".to_owned()),
            (Some(_), _) => None,
        };
        lines.extend(hint.map(|h| ("next", h)));
        lines
    }
}

/// A command as a shell would take it, for printing
#[must_use]
pub fn shell_words(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@+".contains(c)) {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
    }

    fn state(loaded: Option<&str>, listed: Option<bool>) -> HyprState {
        HyprState {
            loaded: loaded.map(|f| (f.to_owned(), false)),
            hyprpm: true,
            listed,
            hyprpm_file: HyprState::hyprpm_file_for("u"),
            built: None,
        }
    }

    fn argvs(steps: &[Step]) -> Vec<String> {
        steps
            .iter()
            .map(|s| match s {
                Step::Run { argv, .. } => shell_words(argv),
                Step::Unload => "unload".to_owned(),
                Step::Verify(file) => format!("verify {}", file.display()),
            })
            .collect()
    }

    #[test]
    fn the_session_names_its_compositor() {
        assert_eq!(Compositor::of_session(env(&[("HYPRLAND_INSTANCE_SIGNATURE", "abc")])), Some(Compositor::Hyprland));
        assert_eq!(Compositor::of_session(env(&[("NIRI_SOCKET", "/run/user/1000/niri.sock")])), Some(Compositor::Niri));
        assert_eq!(Compositor::of_session(env(&[("XDG_CURRENT_DESKTOP", "GNOME:niri")])), Some(Compositor::Niri));
        assert_eq!(Compositor::of_session(env(&[("XDG_CURRENT_DESKTOP", "sway"), ("HYPRLAND_INSTANCE_SIGNATURE", "")])), None);
        assert!(Compositor::Niri.unsupported().is_some() && Compositor::Hyprland.unsupported().is_none());
    }

    #[test]
    fn hyprpm_lists_the_plugin_and_whether_it_is_on() {
        let both = "\x1b[0m→\x1b[0m Repository hyprexpo (by sandwichfarm):\n  │ Plugin hyprexpo\n  └─ enabled: \x1b[32mtrue\n\x1b[0m\n\x1b[0m→\x1b[0m Repository cavawall (by cavawall):\n  │ Plugin cavawall\n  └─ enabled: \x1b[31mfalse\n\x1b[0m\n";
        assert_eq!(hyprpm_enabled(both), Some(false));
        assert_eq!(hyprpm_enabled(&both.replace("31mfalse", "32mtrue")), Some(true));
        assert_eq!(hyprpm_enabled("\x1b[0m→\x1b[0m Repository hyprexpo (by sandwichfarm):\n  │ Plugin hyprexpo\n  └─ enabled: \x1b[32mtrue\n"), None);
    }

    #[test]
    fn install_adds_enables_reloads_and_checks() {
        assert_eq!(
            argvs(&state(None, None).install("https://example.org/cavawall").unwrap()),
            [
                "hyprpm add https://example.org/cavawall",
                "unload",
                "hyprpm enable cavawall",
                "hyprpm reload -n",
                "verify /var/cache/hyprpm/u/cavawall/cavawall.so"
            ]
        );
        assert_eq!(argvs(&state(None, Some(false)).install("r").unwrap())[..2], ["unload", "hyprpm enable cavawall"], "added before: enable");
        assert!(state(Some("/var/cache/hyprpm/u/cavawall/cavawall.so"), Some(true)).install("r").unwrap().is_empty(), "nothing left to do");
        assert!(HyprState { hyprpm: false, ..state(None, None) }.install("r").is_err(), "no hyprpm, no route");
    }

    /// A checkout's build, or one hyprpm rebuilt since it loaded, goes before
    /// hyprpm loads its own
    #[test]
    fn install_loads_hyprpm_s_build_in_place_of_another() {
        assert_eq!(argvs(&state(Some("/home/u/cavawall/hyprland/cavawall.so"), Some(true)).install("r").unwrap())[..2], ["unload", "hyprpm reload -n"]);
        let stale = HyprState { loaded: Some(("/var/cache/hyprpm/u/cavawall/cavawall.so".to_owned(), true)), ..state(None, Some(true)) };
        assert_eq!(argvs(&stale.install("r").unwrap())[0], "unload");
    }

    /// hyprpm built an added repository once, from the commit it had then:
    /// reinstalling builds the newest, whatever is enabled or loaded
    #[test]
    fn reinstall_builds_the_newest_commit() {
        for listed in [Some(true), Some(false)] {
            let steps = argvs(&state(Some("/var/cache/hyprpm/u/cavawall/cavawall.so"), listed).reinstall("r").unwrap());
            assert_eq!(steps, ["hyprpm remove cavawall", "hyprpm add r", "unload", "hyprpm enable cavawall", "hyprpm reload -n", "verify /var/cache/hyprpm/u/cavawall/cavawall.so"], "{listed:?}");
        }
        assert_eq!(argvs(&state(None, None).reinstall("r").unwrap())[0], "hyprpm add r", "never added: nothing to remove");
    }

    #[test]
    fn hyprpm_s_state_names_the_commit_it_built() {
        let state = "[cavawall]\nenabled = true\n\n[repository]\nauthor = 'PatAmigo0'\nhash = 'b8aabcc020adb20bdd737e5e60f19be569fef962'\nname = 'cavawall'\n";
        assert_eq!(hyprpm_commit(state).as_deref(), Some("b8aabcc020adb20bdd737e5e60f19be569fef962"));
        assert_eq!(hyprpm_commit("[repository]\nhash = ''\n"), None);
    }

    #[test]
    fn a_hyprpm_change_asks_for_a_terminal_and_reload_does_not() {
        for step in state(None, None).install("r").unwrap() {
            if let Step::Run { argv, terminal } = step {
                assert_eq!(terminal, argv[1] != "reload", "{argv:?}");
            }
        }
    }

    #[test]
    fn remove_unloads_and_takes_it_out_of_hyprpm() {
        assert_eq!(
            argvs(&state(Some("/var/cache/hyprpm/u/cavawall/cavawall.so"), Some(true)).remove()),
            ["hyprctl plugin unload /var/cache/hyprpm/u/cavawall/cavawall.so", "hyprpm remove cavawall"]
        );
        assert!(state(None, None).remove().is_empty(), "nothing loaded, nothing listed");
    }

    #[test]
    fn a_build_needs_a_checkout() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let steps = argvs(&state(Some("/old/cavawall.so"), None).install_build(here).unwrap());
        assert!(steps[0].starts_with("make -C ") && steps[0].ends_with("/hyprland all"), "{}", steps[0]);
        assert_eq!(steps[1], "unload", "whatever is loaded when the build is done");
        assert!(steps[2].starts_with("hyprctl plugin load ") && steps[2].ends_with("/hyprland/cavawall.so"));
        assert!(state(None, None).install_build(Path::new("/nonexistent")).is_err());
    }

    #[test]
    fn status_says_what_to_do_next() {
        let line = |s: &HyprState, k| s.report().into_iter().find(|(key, _)| *key == k).map(|(_, v)| v);
        assert!(line(&state(None, Some(true)), "next").unwrap().contains("hyprpm update -f"));
        assert_eq!(line(&state(None, None), "hyprpm").as_deref(), Some("not added"));
        let rebuilt = HyprState { loaded: Some(("/x/cavawall.so".to_owned(), true)), ..state(None, Some(true)) };
        assert!(line(&rebuilt, "loaded").unwrap().contains("rebuilt"));
        assert_eq!(line(&state(Some("/var/cache/hyprpm/u/cavawall/cavawall.so"), Some(true)), "next"), None);
    }

    #[test]
    fn printed_commands_quote_what_a_shell_would_split() {
        assert_eq!(shell_words(&["hyprctl".into(), "plugin".into(), "load".into(), "/a b/c.so".into()]), "hyprctl plugin load '/a b/c.so'");
    }

    #[test]
    fn the_plugin_is_found_in_hyprlands_memory_map() {
        let maps = "\
7f10a000-7f10b000 r--p 00000000 103:02 1234   /usr/lib/libc.so.6
7f20a000-7f20b000 r--p 00000000 103:02 5678   /var/cache/hyprpm/u/hyprexpo/hyprexpo.so
7f30a000-7f30b000 r-xp 00001000 103:02 9012   /var/cache/hyprpm/u/cavawall/cavawall.so
";
        assert_eq!(find_mapped(maps), Some(("/var/cache/hyprpm/u/cavawall/cavawall.so".to_owned(), false)));
    }

    #[test]
    fn a_plugin_rebuilt_since_it_loaded_is_marked() {
        let maps = "7f30a000-7f30b000 r-xp 00001000 103:02 9012   /home/u/cavawall/hyprland/cavawall.so (deleted)\n";
        assert_eq!(find_mapped(maps), Some(("/home/u/cavawall/hyprland/cavawall.so".to_owned(), true)));
        assert_eq!(find_mapped("7f10a000-7f10b000 r--p 00000000 103:02 1 /usr/lib/notcavawall.so\n"), None);
    }
}
