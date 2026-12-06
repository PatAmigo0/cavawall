//! Drawing handed to the Hyprland plugin in `hyprland/`: the bar program,
//! its state and each frame's heights go to the compositor, which draws them
//! in its own frame. cavawall then presents nothing: no swap, no GPU
//! submission and no surface commit of its own per frame
//!
//! `hyprland/protocol.hpp` is the other half of the wire format; the two
//! change together

use crate::scene::{Format, Texture, Uniform, Value};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const VERSION: u32 = 7;
const MSG_SETUP: u8 = b'S';
const MSG_HIDE: u8 = b'H';
const MSG_REFUSED: u8 = b'R';
const MSG_MONITOR: u8 = b'M';
const U_FLOAT: u32 = 1;
const U_INT: u32 = 5;
const T_R16UI: u32 = 1;
const T_R8UI: u32 = 3;
const T_RGBA8: u32 = 2;
/// Slots in the ring: the plugin reads every frame since it last looked
/// while the next one fills
const SLOTS: u32 = 8;
/// Damage boxes a slot carries, as many as a frame sends
const RECTS: usize = crate::render::DAMAGE_RECTS;
/// A slot's damage: a u32 count, a u32 of padding, then the boxes
const DAMAGE_RECORD: usize = 8 + RECTS * 16;
/// A damage count meaning the whole region
const DAMAGE_ALL: u32 = u32::MAX;

/// Where the plugin listens once loaded, beside Hyprland's own sockets. None
/// away from Hyprland
pub fn socket_path() -> Option<PathBuf> {
    crate::hypr::socket_dir().map(|d| d.join(".cavawall.sock"))
}

/// Whether frames go through the plugin, and why not when they do not
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    /// Turned off, by the setting named
    Off(&'static str),
    /// Not under Hyprland
    Elsewhere,
    /// Hyprland has not loaded it
    Absent,
    /// The socket is there, and connecting to it failed
    Refused(String),
    /// Connected, to the plugin in this Hyprland process
    Connected { hyprland: Option<i32> },
    /// The plugin turned the scene down, and said why
    Declined(String),
    /// The plugin closed the connection with no reason: unloaded, most likely
    Closed,
}

impl Presence {
    /// For `status`. The socket is looked at now, as it may have come or
    /// gone since
    pub fn describe(&self, socket: Option<&Path>) -> String {
        let there = socket.is_some_and(Path::exists);
        match self {
            Self::Off(why) => format!("off ({why})"),
            Self::Elsewhere => "not on Hyprland".to_owned(),
            Self::Absent if there => "loaded since cavawall started; it switches on the next start".to_owned(),
            Self::Absent => "not loaded".to_owned(),
            Self::Refused(e) => format!("not answering ({e})"),
            Self::Connected { .. } => "drawing".to_owned(),
            Self::Declined(why) => format!("turned the scene down: {why}"),
            // A plugin older than protocol 4 keeps one connection, so a second
            // monitor's drops the first without a word
            Self::Closed if there => "closed the connection; one older than this cavawall does, so rebuild it and load it again".to_owned(),
            Self::Closed => "unloaded".to_owned(),
        }
    }
}

/// Connect to the plugin, when Hyprland has it loaded
pub fn open(socket: &Path) -> (Option<Link>, Presence) {
    if !socket.exists() {
        return (None, Presence::Absent);
    }
    match Link::connect(socket) {
        Ok(link) => {
            let hyprland = link.peer();
            (Some(link), Presence::Connected { hyprland })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (None, Presence::Absent),
        Err(e) => (None, Presence::Refused(e.to_string())),
    }
}

/// Everything the plugin needs to draw what cavawall's own surface would
pub struct Scene<'a> {
    pub monitor: &'a str,
    /// Logical pixels on the monitor, from its top left
    pub region: [i32; 4],
    /// The region's size in the pixels the shaders count in
    pub pixels: [u32; 2],
    /// The GLSL ES vertex and fragment sources
    pub sources: &'a (String, String),
    pub bars: u32,
    pub uniforms: Vec<Uniform>,
    /// Storage buffers by binding point
    pub buffers: Vec<(u32, &'a [u8])>,
    pub textures: Vec<Texture<'a>>,
}

/// A uniform's type code as the protocol has it, its component count and
/// its bytes
fn encode(value: Value) -> (u32, u32, Vec<u8>) {
    let floats = |code, v: &[f32]| (code, v.len() as u32, v.iter().flat_map(|f| f.to_ne_bytes()).collect());
    match value {
        Value::Float(v) => floats(U_FLOAT, &[v]),
        Value::Vec2(v) => floats(U_FLOAT + 1, &v),
        Value::Vec3(v) => floats(U_FLOAT + 2, &v),
        Value::Vec4(v) => floats(U_FLOAT + 3, &v),
        Value::Int(v) => (U_INT, 1, v.to_ne_bytes().to_vec()),
    }
}

/// The GLSL ES 3.20 form of one of cavawall's shader sources: a version and
/// precisions the compositor's GLES context takes. The framebuffer's row 0
/// is the top and its pixels are the monitor's, as it is seen whatever its
/// transform, so a vertex stage's `main` is wrapped to flip Y, and a
/// fragment stage maps the framebuffer's pixel back onto the surface's
pub fn es_source(src: &str, defines: &str, vertex: bool) -> String {
    let rest = src.split_once('\n').map_or("", |(_, rest)| rest);
    let head = "#version 320 es\nprecision highp float;\nprecision highp int;\nprecision highp sampler2D;\nprecision highp usampler2D;\n#define PLUGIN\n";
    if vertex {
        format!("{head}{defines}#define main cava_main\n{rest}\n#undef main\nuniform float FlipY;\nvoid main() {{\n    cava_main();\n    gl_Position.y *= FlipY;\n}}\n")
    } else {
        // The framebuffer's pixel back to this surface's: `FragMap` is the
        // region's bottom left in framebuffer pixels, then one framebuffer
        // pixel's size in surface pixels, y flipped
        let map = "uniform vec4 FragMap;\n#define SURFACE_PX ((gl_FragCoord.xy - FragMap.xy) * FragMap.zw)\n";
        format!("{head}{defines}{map}{rest}")
    }
}

/// The open connection to the plugin, and the memory the current scene's
/// heights live in. The scene's own memory is the plugin's once sent
pub struct Link {
    socket: OwnedFd,
    frames: Option<OwnedFd>,
    /// The heights' memfd, mapped: the sequence word, the ring of slots, then
    /// each slot's damage
    ring: *mut u8,
    ring_size: usize,
    /// Where the first slot's damage starts in the mapping
    damage_at: usize,
    bars: usize,
    sequence: u64,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.unmap();
    }
}

/// `n` rounded up to 16, where every blob starts
const fn aligned(n: usize) -> usize {
    n.div_ceil(16) * 16
}

/// Where the ring starts in the heights' memfd, past the sequence word
const RING_AT: usize = 16;

/// A memfd that can be sealed
fn memfd(name: &std::ffi::CStr) -> io::Result<OwnedFd> {
    // SAFETY: the name is NUL-terminated; the result is checked
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor nothing else owns
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `fd` at `len` bytes, sealed with `seals`
fn size_and_seal(fd: &OwnedFd, len: usize, seals: libc::c_int) -> io::Result<()> {
    // SAFETY: plain syscalls on a descriptor owned here
    unsafe {
        if libc::ftruncate(fd.as_raw_fd(), libc::off_t::try_from(len).map_err(io::Error::other)?) < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// All of `data` at `offset` in `fd`
fn write_at(fd: &OwnedFd, mut data: &[u8], mut offset: usize) -> io::Result<()> {
    while !data.is_empty() {
        let at = libc::off_t::try_from(offset).map_err(io::Error::other)?;
        // SAFETY: pwrite reads at most `data.len()` bytes from it
        let n = unsafe { libc::pwrite(fd.as_raw_fd(), data.as_ptr().cast(), data.len(), at) };
        match usize::try_from(n) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                data = &data[n..];
                offset += n;
            }
            Err(_) => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

impl Link {
    fn connect(path: &Path) -> io::Result<Self> {
        // SAFETY: plain syscalls on descriptors created and owned here
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let socket = OwnedFd::from_raw_fd(fd);
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let path = path.as_os_str().as_encoded_bytes();
            if path.len() >= addr.sun_path.len() {
                return Err(io::Error::other("plugin socket path too long"));
            }
            for (d, s) in addr.sun_path.iter_mut().zip(path) {
                *d = *s as libc::c_char;
            }
            let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            if libc::connect(socket.as_raw_fd(), (&raw const addr).cast(), len) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { socket, frames: None, ring: std::ptr::null_mut(), ring_size: 0, damage_at: 0, bars: 0, sequence: 0 })
        }
    }

    /// Readable or hung up when the plugin goes away
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }

    /// The process on the other end: Hyprland
    fn peer(&self) -> Option<i32> {
        // SAFETY: getsockopt writes at most `len` bytes into the ucred
        unsafe {
            let mut cred: libc::ucred = std::mem::zeroed();
            let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            let ok = libc::getsockopt(self.socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &raw mut len) == 0;
            (ok && cred.pid > 0).then_some(cred.pid)
        }
    }

    fn unmap(&mut self) {
        if !self.ring.is_null() {
            // SAFETY: the mapping is this struct's own, made in `setup`
            unsafe { libc::munmap(self.ring.cast(), self.ring_size) };
            self.ring = std::ptr::null_mut();
        }
    }

    /// Hand the plugin a scene, replacing the last. The scene is written
    /// straight into its own memfd, sealed against writes too and closed once
    /// sent: the plugin unmaps it when GL holds it, and the kernel frees it
    ///
    /// # Errors
    /// The plugin went away, or the memory could not be made
    pub fn setup(&mut self, scene: &Scene) -> io::Result<()> {
        let image = memfd(c"cavawall-scene")?;
        let mut end = 0;
        let mut put = |data: &[u8]| -> io::Result<[u32; 2]> {
            let at = end;
            write_at(&image, data, at)?;
            end = aligned(at + data.len());
            // Past 4 GB the offsets cannot say where: checked once the scene is whole
            Ok([u32::try_from(at).unwrap_or(u32::MAX), u32::try_from(data.len()).unwrap_or(u32::MAX)])
        };
        let monitor = put(scene.monitor.as_bytes())?;
        let vertex = put(scene.sources.0.as_bytes())?;
        let fragment = put(scene.sources.1.as_bytes())?;
        let mut records = Vec::new();
        for u in &scene.uniforms {
            let (kind, count, bytes) = encode(u.value);
            let (name, values) = (put(u.name.to_bytes())?, put(&bytes)?);
            for v in [name[0], name[1], kind, count, values[0], values[1]] {
                records.extend_from_slice(&v.to_ne_bytes());
            }
        }
        let uniforms_at = put(&records)?[0];
        records.clear();
        for (binding, data) in &scene.buffers {
            let data = put(data)?;
            for v in [*binding, data[0], data[1]] {
                records.extend_from_slice(&v.to_ne_bytes());
            }
        }
        let buffers_at = put(&records)?[0];
        records.clear();
        for t in &scene.textures {
            let data = put(t.data)?;
            let format = match t.format {
                Format::R8ui => T_R8UI,
                Format::R16ui => T_R16UI,
                Format::Rgba8 => T_RGBA8,
            };
            for v in [t.unit, format, t.size.0, t.size.1, data[0], data[1]] {
                records.extend_from_slice(&v.to_ne_bytes());
            }
        }
        let textures_at = put(&records)?[0];
        if u32::try_from(end).is_err() {
            return Err(io::Error::other("the scene is past the 4 GB the protocol's offsets reach"));
        }
        // Sealed at its size: memory shrinking under the plugin's mapping
        // would crash the compositor, so the plugin refuses it unsealed
        size_and_seal(&image, end.max(16), libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL)?;
        let bars = scene.bars as usize;
        let damage_at = (RING_AT + bars * 2 * SLOTS as usize).next_multiple_of(8);
        let ring_size = damage_at + SLOTS as usize * DAMAGE_RECORD;
        let heights = memfd(c"cavawall-heights")?;
        size_and_seal(&heights, ring_size, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL)?;

        let mut setup = vec![MSG_SETUP];
        let region = scene.region.map(i32::cast_unsigned);
        let fields = [
            VERSION, monitor[0], monitor[1], region[0], region[1], region[2], region[3], scene.pixels[0], scene.pixels[1], vertex[0], vertex[1], fragment[0], fragment[1],
            RING_AT as u32, SLOTS, scene.bars, 0, damage_at as u32, RECTS as u32, scene.uniforms.len() as u32, scene.buffers.len() as u32, scene.textures.len() as u32,
            uniforms_at, buffers_at, textures_at,
        ];
        for v in fields {
            setup.extend_from_slice(&v.to_ne_bytes());
        }
        // SAFETY: syscalls on descriptors made and owned here; the mapping is
        // as long as the memory it maps
        unsafe {
            let ring = libc::mmap(std::ptr::null_mut(), ring_size, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, heights.as_raw_fd(), 0);
            if ring == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            let frames = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            if frames < 0 {
                libc::munmap(ring, ring_size);
                return Err(io::Error::last_os_error());
            }
            let frames = OwnedFd::from_raw_fd(frames);
            send(self.socket.as_raw_fd(), &setup, &[image.as_raw_fd(), heights.as_raw_fd(), frames.as_raw_fd()]).inspect_err(|_| {
                libc::munmap(ring, ring_size);
            })?;
            self.unmap();
            self.ring = ring.cast();
            self.ring_size = ring_size;
            self.damage_at = damage_at;
            self.frames = Some(frames);
        }
        self.bars = bars;
        self.sequence = 0;
        Ok(())
    }

    /// One frame's heights, a height a bar
    #[expect(clippy::cast_ptr_alignment, reason = "the mapping is page-aligned and the sequence word sits at its start")]
    /// One frame's heights, and the boxes they changed in the region's pixels
    /// from its top left; None for all of it
    pub fn frame(&mut self, heights: &[u16], damage: Option<&[[i32; 4]]>) {
        let Some(frames) = &self.frames else { return };
        if self.ring.is_null() || heights.len() < self.bars {
            return;
        }
        let heights = crate::scene::u16_bytes(&heights[..self.bars]);
        let next = self.sequence + 1;
        let slot = RING_AT + (next % u64::from(SLOTS)) as usize * self.bars * 2;
        let record = self.damage_at + (next % u64::from(SLOTS)) as usize * DAMAGE_RECORD;
        let (count, rects) = match damage {
            Some(r) if r.len() <= RECTS => (r.len() as u32, r),
            _ => (DAMAGE_ALL, &[][..]),
        };
        // SAFETY: the slot and the sequence word lie inside the mapping, made
        // for exactly this layout in `setup`; the plugin only reads them
        unsafe {
            std::ptr::copy_nonoverlapping(heights.as_ptr(), self.ring.add(slot), self.bars * 2);
            std::ptr::copy_nonoverlapping(count.to_ne_bytes().as_ptr(), self.ring.add(record), 4);
            std::ptr::copy_nonoverlapping(rects.as_ptr().cast::<u8>(), self.ring.add(record + 8), rects.len() * 16);
            (*self.ring.cast::<AtomicU64>()).store(next, Ordering::Release);
            let one = 1u64;
            libc::write(frames.as_raw_fd(), (&raw const one).cast(), 8);
        }
        self.sequence = next;
    }

    /// Stop drawing until the next frame
    pub fn hide(&self) {
        let _ = send(self.socket.as_raw_fd(), &[MSG_HIDE], &[]);
    }

    /// Why the plugin closed, when it said: read once the socket hangs up
    pub fn reason(&self) -> Option<String> {
        refusal(self.socket.as_fd())
    }

    /// What the plugin said since the last look: the newest word on its
    /// monitor, or that it went away and why
    pub fn receive(&self) -> Heard {
        let mut heard = Heard::Nothing;
        let mut buf = [0u8; 4096];
        loop {
            // SAFETY: recv writes at most the buffer's length into it
            let n = unsafe { libc::recv(self.socket.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
            let Ok(n) = usize::try_from(n) else {
                // Nothing more waiting; any other error is the plugin gone
                let e = io::Error::last_os_error();
                return if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) { heard } else { Heard::Gone(None) };
            };
            match buf[..n].split_first() {
                None => return Heard::Gone(None),
                Some((&MSG_REFUSED, why)) => return Heard::Gone(Some(String::from_utf8_lossy(why).trim().to_owned())),
                Some((&MSG_MONITOR, &[on])) => heard = Heard::Monitor(on != 0),
                Some(_) => {}
            }
        }
    }
}

/// What the plugin said, as `Link::receive` reads it
#[derive(Debug, PartialEq, Eq)]
pub enum Heard {
    Nothing,
    /// Its monitor shows something, or went dark
    Monitor(bool),
    /// It closed the connection, saying why when it refused a setup
    Gone(Option<String>),
}

/// The text of a refusal waiting on `socket`, if one is
fn refusal(socket: BorrowedFd<'_>) -> Option<String> {
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: recv writes at most the buffer's length into it
        let n = unsafe { libc::recv(socket.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
        let Ok(n) = usize::try_from(n) else { return None };
        match buf[..n].split_first() {
            None => return None,
            Some((&MSG_REFUSED, why)) => return Some(String::from_utf8_lossy(why).trim().to_owned()),
            Some(_) => {}
        }
    }
}

/// One message, with descriptors attached when there are any
fn send(socket: i32, data: &[u8], fds: &[i32]) -> io::Result<()> {
    // u64s, so the header written into it is aligned
    let mut control = [0u64; 8];
    let mut iov = libc::iovec { iov_base: data.as_ptr().cast_mut().cast(), iov_len: data.len() };
    // SAFETY: msghdr is plain data; every pointer in it outlives the call
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        if !fds.is_empty() {
            let len = std::mem::size_of_val(fds) as u32;
            if libc::CMSG_SPACE(len) as usize > std::mem::size_of_val(&control) {
                return Err(io::Error::other("more descriptors than one message carries"));
            }
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(len) as usize;
            let c = libc::CMSG_FIRSTHDR(&raw const msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(len) as usize;
            std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(c), std::mem::size_of_val(fds));
        }
        if libc::sendmsg(socket, &raw const msg, libc::MSG_NOSIGNAL) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_says_why_frames_skip_the_plugin() {
        let missing = Path::new("/nonexistent/.cavawall.sock");
        let here = std::env::current_exe().unwrap();
        assert_eq!(Presence::Absent.describe(Some(missing)), "not loaded");
        assert!(Presence::Absent.describe(Some(&here)).starts_with("loaded since"), "a socket made after startup");
        assert_eq!(Presence::Closed.describe(Some(missing)), "unloaded");
        assert!(Presence::Closed.describe(Some(&here)).starts_with("closed the connection"), "still loaded, and no reason given");
        assert_eq!(Presence::Declined("not sealed".to_owned()).describe(Some(&here)), "turned the scene down: not sealed");
        assert_eq!(Presence::Off("CAVAWALL_PLUGIN=0").describe(None), "off (CAVAWALL_PLUGIN=0)");
    }

    /// The plugin's last word before it closes, past anything else queued
    #[test]
    fn a_refusal_is_read_after_the_hangup() {
        let pair = || {
            let mut fds = [0; 2];
            // SAFETY: two ints for socketpair to fill
            assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) }, 0);
            // SAFETY: fresh descriptors, each owned once
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
        };
        let (ours, plugin) = pair();
        for msg in [&b"X"[..], b"Rthe memory is not sealed against shrinking"] {
            // SAFETY: send reads the slice's own length
            assert!(unsafe { libc::send(plugin.as_raw_fd(), msg.as_ptr().cast(), msg.len(), 0) } > 0);
        }
        drop(plugin);
        assert_eq!(refusal(ours.as_fd()).as_deref(), Some("the memory is not sealed against shrinking"));
        let (ours, plugin) = pair();
        drop(plugin);
        assert_eq!(refusal(ours.as_fd()), None, "unloaded: a hangup with nothing said");
    }

    #[test]
    fn opening_a_missing_socket_is_absent_and_a_dead_one_refused() {
        let dir = std::env::temp_dir().join(format!("cavawall-plugin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join(".cavawall.sock");
        assert!(matches!(open(&socket), (None, Presence::Absent)));
        // A socket file nobody listens on, as a crashed Hyprland leaves
        drop(std::os::unix::net::UnixDatagram::bind(&socket).unwrap());
        assert!(matches!(open(&socket), (None, Presence::Refused(_))));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
