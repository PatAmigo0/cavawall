//! Which monitors are showing a fullscreen window, from Hyprland's own IPC
//!
//! A covered monitor cannot show the bars, and drawing under a game costs the
//! compositor GPU time nobody sees (~13pp of Hyprland's at 30fps, measured).
//! Only VISIBLE fullscreen windows count: one on a monitor's active workspace,
//! or on a special workspace open over it. A fullscreen window left on a
//! hidden workspace covers nothing.
//!
//! Events arrive on `.socket2.sock` and the answer is re-derived from
//! `.socket.sock` on each burst, never from an event's payload. No
//! subprocesses: one connect, one batched read

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// Events that can change whether a fullscreen window is visible. Not
/// `activewindow`: Hyprland re-sends it on every title change, about once a
/// second from a browser tab, and focus alone cannot change the answer
const WATCHED: [&str; 10] = [
    "fullscreen",
    "openwindow",
    "closewindow",
    "movewindow",
    "moveworkspace",
    "workspace",
    "focusedmon",
    "activespecial",
    "monitoradded",
    "monitorremoved",
];

/// `CAVAWALL_HYPR_RUNTIME` first: a test instance runs with a private
/// `XDG_RUNTIME_DIR` and still has to find the compositor's sockets
pub(crate) fn socket_dir() -> Option<PathBuf> {
    let sig = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let run = std::env::var_os("CAVAWALL_HYPR_RUNTIME").or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))?;
    Some(PathBuf::from(run).join("hypr").join(sig))
}

/// The event stream, non-blocking, or None away from Hyprland
pub fn events() -> Option<UnixStream> {
    let s = UnixStream::connect(socket_dir()?.join(".socket2.sock")).ok()?;
    s.set_nonblocking(true).ok()?;
    Some(s)
}

/// Drain what the event socket holds: Some(true) when anything in it can
/// change coverage, None once Hyprland has closed it. A closed socket stays
/// readable forever, so the caller must drop it rather than wait for more.
/// Lines are only ever matched, never trusted
pub fn relevant(events: &mut UnixStream, partial: &mut Vec<u8>) -> Option<bool> {
    let mut buf = [0u8; 4096];
    let mut hit = false;
    loop {
        match events.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => partial.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => return None,
        }
    }
    // One drain at the end, not one per line; matching stops at the first hit
    let mut start = 0;
    while let Some(nl) = partial[start..].iter().position(|&b| b == b'\n') {
        let line = &partial[start..start + nl];
        let name = line.split(|&b| b == b'>').next().unwrap_or(line);
        hit = hit || WATCHED.iter().any(|w| w.as_bytes() == name);
        start += nl + 1;
    }
    partial.drain(..start);
    Some(hit)
}

/// The one question asked: every monitor and every window, in one reply
const QUERY: &[u8] = b"[[BATCH]]j/monitors;j/clients";

/// Monitor names showing a fullscreen window right now, waiting for the
/// answer. Only at startup, before anything is drawn; the running instance
/// asks through `query` and the event loop instead. None when Hyprland could
/// not be read - which is not "nothing is covered" and must not be treated
/// as it
pub fn covered() -> Option<BTreeSet<String>> {
    let mut s = UnixStream::connect(socket_dir()?.join(".socket.sock")).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    s.write_all(QUERY).ok()?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).ok()?;
    parse_covered(&raw)
}

/// Ask without waiting: the request is written - a few dozen bytes, which a
/// fresh socket always takes whole - and the reply is left for the event
/// loop to read as it arrives. Hyprland closes the socket after answering,
/// and that end is when the reply is complete
pub fn query() -> Option<UnixStream> {
    let mut s = UnixStream::connect(socket_dir()?.join(".socket.sock")).ok()?;
    s.write_all(QUERY).ok()?;
    s.set_nonblocking(true).ok()?;
    Some(s)
}

/// Read what has arrived of a reply: Some(true) once it is complete
pub fn read_reply(s: &mut UnixStream, raw: &mut Vec<u8>) -> Option<bool> {
    let mut buf = [0u8; 16384];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return Some(true),
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Some(false),
            Err(_) => return None,
        }
    }
}

/// A workspace by name: special workspaces carry no id in Hyprland's IPC.
/// An empty name is no workspace, as on a monitor with no special one open
#[derive(serde::Deserialize)]
struct Workspace<'a> {
    #[serde(borrow)]
    name: std::borrow::Cow<'a, str>,
}

/// The fields read from `j/monitors`; serde skips the rest unbuilt
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Monitor<'a> {
    #[serde(borrow)]
    name: std::borrow::Cow<'a, str>,
    #[serde(borrow)]
    active_workspace: Option<Workspace<'a>>,
    #[serde(borrow)]
    special_workspace: Option<Workspace<'a>>,
}

/// The fields read from `j/clients`
#[derive(serde::Deserialize)]
struct Client<'a> {
    /// Maximized counts too: it covers the work area, bars and all
    #[serde(default)]
    fullscreen: i64,
    #[serde(borrow)]
    workspace: Option<Workspace<'a>>,
    /// An unmapped window, or one hidden in a group, shows nothing. A
    /// Hyprland too old to say counts every window as shown
    #[serde(default = "shown")]
    mapped: bool,
    #[serde(default)]
    hidden: bool,
}

const fn shown() -> bool {
    true
}

fn named<'w>(w: Option<&'w Workspace<'_>>) -> Option<&'w str> {
    w.map(|w| &*w.name).filter(|n| !n.is_empty())
}

/// The covered monitors from a complete reply
pub fn parse_covered(raw: &[u8]) -> Option<BTreeSet<String>> {
    // Two documents back to back, the monitors then the clients
    let mut docs = serde_json::Deserializer::from_slice(raw);
    let monitors: Vec<Monitor<'_>> = serde::Deserialize::deserialize(&mut docs).ok()?;
    let clients: Vec<Client<'_>> = serde::Deserialize::deserialize(&mut docs).ok()?;

    let fullscreen_ws: Vec<&str> = clients
        .iter()
        .filter(|c| c.fullscreen != 0 && c.mapped && !c.hidden)
        .filter_map(|c| named(c.workspace.as_ref()))
        .collect();
    let mut out = BTreeSet::new();
    for m in &monitors {
        let visible = [named(m.active_workspace.as_ref()), named(m.special_workspace.as_ref())];
        if visible.iter().flatten().any(|w| fullscreen_ws.contains(w)) {
            out.insert(m.name.clone().into_owned());
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{parse_covered, relevant};
    use std::collections::BTreeSet;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    const MONITORS: &str = r#"[
        {"name":"eDP-1","activeWorkspace":{"address":"13","id":13,"type":"normal","name":"13"},
         "specialWorkspace":{"address":"special:vm","type":"special","name":"special:vm"}},
        {"name":"DP-1","activeWorkspace":{"address":"2","id":2,"type":"normal","name":"2"},
         "specialWorkspace":{"address":"","type":"","name":""}}
    ]"#;

    fn covered(clients: &str) -> Option<BTreeSet<String>> {
        parse_covered(format!("{MONITORS}\n\n\n{clients}").as_bytes())
    }

    #[test]
    fn fullscreen_on_an_open_special_workspace_covers_its_monitor() {
        let vm = r#"[{"fullscreen":2,"workspace":{"address":"special:vm","type":"special","name":"special:vm"}}]"#;
        assert_eq!(covered(vm), Some(BTreeSet::from(["eDP-1".to_owned()])));
    }

    #[test]
    fn fullscreen_on_a_hidden_workspace_covers_nothing() {
        let hidden = r#"[{"fullscreen":2,"workspace":{"address":"special:music","type":"special","name":"special:music"}},
                         {"fullscreen":1,"workspace":{"address":"5","id":5,"type":"normal","name":"5"}},
                         {"fullscreen":0,"workspace":{"address":"2","id":2,"type":"normal","name":"2"}}]"#;
        assert_eq!(covered(hidden), Some(BTreeSet::new()));
    }

    #[test]
    fn an_unmapped_or_hidden_fullscreen_window_covers_nothing() {
        let ghosts = r#"[{"fullscreen":2,"mapped":false,"hidden":false,"workspace":{"address":"2","id":2,"type":"normal","name":"2"}},
                         {"fullscreen":2,"mapped":true,"hidden":true,"workspace":{"address":"2","id":2,"type":"normal","name":"2"}}]"#;
        assert_eq!(covered(ghosts), Some(BTreeSet::new()));
    }

    #[test]
    fn fullscreen_on_an_active_workspace_covers_its_monitor() {
        let game = r#"[{"fullscreen":2,"workspace":{"address":"2","id":2,"type":"normal","name":"2"}}]"#;
        assert_eq!(covered(game), Some(BTreeSet::from(["DP-1".to_owned()])));
    }

    #[test]
    fn matches_only_watched_events_and_reports_a_closed_socket() {
        let (mut tx, mut rx) = UnixStream::pair().expect("pair");
        rx.set_nonblocking(true).expect("nonblocking");
        let mut partial = Vec::new();
        tx.write_all(b"activewindow>>kitty,title\nwindowtitle>>0x1\n").expect("write");
        assert_eq!(relevant(&mut rx, &mut partial), Some(false), "title noise is not coverage");
        tx.write_all(b"fullscreen>>1\nworkspa").expect("write");
        assert_eq!(relevant(&mut rx, &mut partial), Some(true));
        assert_eq!(partial, b"workspa", "a split line waits for its end");
        drop(tx);
        assert_eq!(relevant(&mut rx, &mut partial), None, "EOF is closed, not quiet");
    }
}
