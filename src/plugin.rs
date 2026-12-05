//! Drawing handed to the Hyprland plugin in `hyprland/`: the bar program,
//! its state and each frame's heights go to the compositor, which draws them
//! in its own frame. cavawall then presents nothing: no swap, no GPU
//! submission and no surface commit of its own per frame
//!
//! `hyprland/protocol.hpp` is the other half of the wire format; the two
//! change together

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const VERSION: u32 = 2;
const MSG_SETUP: u8 = b'S';
const MSG_HIDE: u8 = b'H';
const MSG_REFUSED: u8 = b'R';
const U_FLOAT: u32 = 1;
const U_INT: u32 = 5;
const U_UINT: u32 = 6;
const T_R16UI: u32 = 1;
const T_RGBA8: u32 = 2;
/// Height slots in the ring: the plugin reads the newest while the next fills
const SLOTS: u32 = 3;
/// The plugin's file name, as Hyprland maps it
const FILE: &str = "cavawall.so";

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
            Self::Closed if there => "closed the connection".to_owned(),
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

/// The plugin's file as Hyprland mapped it, read from its memory map, and
/// whether that file has been replaced on disk since it loaded
pub fn loaded_file(hyprland: i32) -> Option<(String, bool)> {
    find_mapped(&std::fs::read_to_string(format!("/proc/{hyprland}/maps")).ok()?)
}

/// The plugin's line in a `/proc/<pid>/maps`, whose path is everything from
/// the first slash
fn find_mapped(maps: &str) -> Option<(String, bool)> {
    maps.lines().find_map(|line| {
        let path = &line[line.find('/')?..];
        let file = path.strip_suffix(" (deleted)");
        let name = Path::new(file.unwrap_or(path)).file_name()?;
        (name == FILE).then(|| (file.unwrap_or(path).to_owned(), file.is_some()))
    })
}

/// One uniform as the plugin sets it: its GL type code and raw values
pub struct Uniform {
    name: String,
    kind: u32,
    count: u32,
    values: Vec<u8>,
}

/// Everything the plugin needs to draw what cavawall's own surface would
pub struct Scene {
    pub monitor: String,
    /// Logical pixels on the monitor, from its top left
    pub region: [i32; 4],
    /// The region's size in the pixels the shaders count in
    pub pixels: [u32; 2],
    pub vertex: String,
    pub fragment: String,
    pub bars: u32,
    uniforms: Vec<Uniform>,
    buffers: Vec<(u32, Vec<u8>)>,
    textures: Vec<(u32, u32, u32, u32, Vec<u8>)>,
}

impl Scene {
    pub fn new(monitor: String, (region, pixels): ([i32; 4], [u32; 2]), (vertex, fragment): (String, String), bars: u32) -> Self {
        Self { monitor, region, pixels, vertex, fragment, bars, uniforms: Vec::new(), buffers: Vec::new(), textures: Vec::new() }
    }

    /// The program's uniforms, the storage buffers bound for it and the
    /// textures on units 0 and 1, read back from the live GL state: the same
    /// values whichever code set them
    ///
    /// # Safety
    /// A GL context is current and `program` is a linked program in it
    pub unsafe fn capture(&mut self, program: u32) {
        // SAFETY: the caller guarantees a current context; every buffer
        // handed to GL below is sized for what GL writes into it
        unsafe {
            let mut count = 0;
            gl::GetProgramiv(program, gl::ACTIVE_UNIFORMS, &raw mut count);
            for i in 0..count.max(0).cast_unsigned() {
                let mut name = [0u8; 128];
                let (mut len, mut size, mut kind) = (0, 0, 0);
                gl::GetActiveUniform(program, i, name.len() as i32, &raw mut len, &raw mut size, &raw mut kind, name.as_mut_ptr().cast());
                let Ok(cname) = CStr::from_bytes_until_nul(&name) else { continue };
                let location = gl::GetUniformLocation(program, cname.as_ptr());
                if location < 0 {
                    continue;
                }
                let (code, parts) = match kind {
                    gl::FLOAT => (U_FLOAT, 1),
                    gl::FLOAT_VEC2 => (U_FLOAT + 1, 2),
                    gl::FLOAT_VEC3 => (U_FLOAT + 2, 3),
                    gl::FLOAT_VEC4 => (U_FLOAT + 3, 4),
                    gl::INT | gl::SAMPLER_2D | gl::UNSIGNED_INT_SAMPLER_2D | gl::INT_SAMPLER_2D => (U_INT, 1),
                    gl::UNSIGNED_INT => (U_UINT, 1),
                    _ => continue,
                };
                let mut values = vec![0u8; 16];
                match code {
                    U_INT => gl::GetUniformiv(program, location, values.as_mut_ptr().cast()),
                    U_UINT => gl::GetUniformuiv(program, location, values.as_mut_ptr().cast()),
                    _ => gl::GetUniformfv(program, location, values.as_mut_ptr().cast()),
                }
                values.truncate(parts * 4);
                self.uniforms.push(Uniform { name: cname.to_string_lossy().into_owned(), kind: code, count: parts as u32, values });
            }
            let mut bound = 0;
            gl::GetIntegerv(gl::SHADER_STORAGE_BUFFER_BINDING, &raw mut bound);
            for binding in 0..8u32 {
                let mut buffer = 0;
                gl::GetIntegeri_v(gl::SHADER_STORAGE_BUFFER_BINDING, binding, &raw mut buffer);
                if buffer <= 0 {
                    continue;
                }
                gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, buffer.cast_unsigned());
                let mut size = 0;
                gl::GetBufferParameteriv(gl::SHADER_STORAGE_BUFFER, gl::BUFFER_SIZE, &raw mut size);
                let mut data = vec![0u8; size.max(0).cast_unsigned() as usize];
                gl::GetBufferSubData(gl::SHADER_STORAGE_BUFFER, 0, data.len() as isize, data.as_mut_ptr().cast());
                self.buffers.push((binding, data));
            }
            gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, bound.cast_unsigned());
            let mut active = 0;
            gl::GetIntegerv(gl::ACTIVE_TEXTURE, &raw mut active);
            for unit in 0..2u32 {
                gl::ActiveTexture(gl::TEXTURE0 + unit);
                let mut texture = 0;
                gl::GetIntegerv(gl::TEXTURE_BINDING_2D, &raw mut texture);
                if texture <= 0 {
                    continue;
                }
                let (mut w, mut h, mut format) = (0, 0, 0);
                gl::GetTexLevelParameteriv(gl::TEXTURE_2D, 0, gl::TEXTURE_WIDTH, &raw mut w);
                gl::GetTexLevelParameteriv(gl::TEXTURE_2D, 0, gl::TEXTURE_HEIGHT, &raw mut h);
                gl::GetTexLevelParameteriv(gl::TEXTURE_2D, 0, gl::TEXTURE_INTERNAL_FORMAT, &raw mut format);
                let (w, h) = (w.max(0).cast_unsigned(), h.max(0).cast_unsigned());
                let (code, bytes, layout, kind) = match format.cast_unsigned() {
                    gl::R16UI => (T_R16UI, 2, gl::RED_INTEGER, gl::UNSIGNED_SHORT),
                    _ => (T_RGBA8, 4, gl::RGBA, gl::UNSIGNED_BYTE),
                };
                // In usize: a u32 product wraps at 32768 squared, and GetTexImage takes no length
                let mut data = vec![0u8; w as usize * h as usize * bytes];
                gl::PixelStorei(gl::PACK_ALIGNMENT, 1);
                gl::GetTexImage(gl::TEXTURE_2D, 0, layout, kind, data.as_mut_ptr().cast());
                gl::PixelStorei(gl::PACK_ALIGNMENT, 4);
                self.textures.push((unit, code, w, h, data));
            }
            gl::ActiveTexture(active.cast_unsigned());
        }
    }
}

/// The GLSL ES 3.20 form of one of cavawall's shader sources: a version and
/// precisions the compositor's GLES context takes. The framebuffer's row 0
/// is the top and its pixels are the monitor's, so a vertex stage's `main`
/// is wrapped to flip Y, and a fragment stage maps the framebuffer's pixel
/// back onto the surface's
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

/// The open connection to the plugin, and the memory the current scene and
/// its heights live in
pub struct Link {
    socket: OwnedFd,
    frames: Option<OwnedFd>,
    map: *mut u8,
    size: usize,
    heights: usize,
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
            Ok(Self { socket, frames: None, map: std::ptr::null_mut(), size: 0, heights: 0, bars: 0, sequence: 0 })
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
        if !self.map.is_null() {
            // SAFETY: the mapping is this struct's own, made in `setup`
            unsafe { libc::munmap(self.map.cast(), self.size) };
            self.map = std::ptr::null_mut();
        }
    }

    /// Hand the plugin a scene, replacing the last
    ///
    /// # Errors
    /// The plugin went away, or the memory could not be made
    pub fn setup(&mut self, scene: &Scene) -> io::Result<()> {
        let mut image = vec![0u8; 64];
        let mut put = |data: &[u8]| -> [u32; 2] {
            let at = image.len();
            image.extend_from_slice(data);
            image.resize(aligned(image.len()), 0);
            // Past 4 GB the offsets cannot say where: checked once the image is whole
            [u32::try_from(at).unwrap_or(u32::MAX), u32::try_from(data.len()).unwrap_or(u32::MAX)]
        };
        let monitor = put(scene.monitor.as_bytes());
        let vertex = put(scene.vertex.as_bytes());
        let fragment = put(scene.fragment.as_bytes());
        let mut records = Vec::new();
        for u in &scene.uniforms {
            let (name, values) = (put(u.name.as_bytes()), put(&u.values));
            for v in [name[0], name[1], u.kind, u.count, values[0], values[1]] {
                records.extend_from_slice(&v.to_ne_bytes());
            }
        }
        let uniforms_at = put(&records)[0];
        records.clear();
        for (binding, data) in &scene.buffers {
            let data = put(data);
            for v in [*binding, data[0], data[1]] {
                records.extend_from_slice(&v.to_ne_bytes());
            }
        }
        let buffers_at = put(&records)[0];
        records.clear();
        for (unit, format, w, h, data) in &scene.textures {
            let data = put(data);
            for v in [*unit, *format, *w, *h, data[0], data[1]] {
                records.extend_from_slice(&v.to_ne_bytes());
            }
        }
        let textures_at = put(&records)[0];
        let bars = scene.bars as usize;
        let heights = put(&vec![0u8; bars * 2 * SLOTS as usize])[0];
        if u32::try_from(image.len()).is_err() {
            return Err(io::Error::other("the scene is past the 4 GB the protocol's offsets reach"));
        }

        let mut setup = vec![MSG_SETUP];
        let region = scene.region.map(i32::cast_unsigned);
        let fields = [
            VERSION, monitor[0], monitor[1], region[0], region[1], region[2], region[3], scene.pixels[0], scene.pixels[1], vertex[0], vertex[1], fragment[0], fragment[1],
            heights, SLOTS, scene.bars, 0, scene.uniforms.len() as u32, scene.buffers.len() as u32, scene.textures.len() as u32,
            uniforms_at, buffers_at, textures_at,
        ];
        for v in fields {
            setup.extend_from_slice(&v.to_ne_bytes());
        }

        // SAFETY: syscalls on descriptors made and owned here; the mapping
        // is as long as the memory it maps
        unsafe {
            let memfd = libc::memfd_create(c"cavawall".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
            if memfd < 0 {
                return Err(io::Error::last_os_error());
            }
            let memfd = OwnedFd::from_raw_fd(memfd);
            if libc::ftruncate(memfd.as_raw_fd(), image.len() as libc::off_t) < 0 {
                return Err(io::Error::last_os_error());
            }
            // Sealed at its size: memory shrinking under the plugin's mapping
            // would crash the compositor, so the plugin refuses it unsealed
            if libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL) < 0 {
                return Err(io::Error::last_os_error());
            }
            let map = libc::mmap(std::ptr::null_mut(), image.len(), libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, memfd.as_raw_fd(), 0);
            if map == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            std::ptr::copy_nonoverlapping(image.as_ptr(), map.cast::<u8>(), image.len());
            let frames = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            if frames < 0 {
                libc::munmap(map, image.len());
                return Err(io::Error::last_os_error());
            }
            let frames = OwnedFd::from_raw_fd(frames);
            send(self.socket.as_raw_fd(), &setup, &[memfd.as_raw_fd(), frames.as_raw_fd()]).inspect_err(|_| {
                libc::munmap(map, image.len());
            })?;
            self.unmap();
            self.map = map.cast();
            self.size = image.len();
            self.frames = Some(frames);
        }
        self.heights = heights as usize;
        self.bars = bars;
        self.sequence = 0;
        Ok(())
    }

    /// One frame's heights, two bytes a bar as cava writes them
    #[expect(clippy::cast_ptr_alignment, reason = "the mapping is page-aligned and the sequence word sits at its start")]
    pub fn frame(&mut self, heights: &[u8]) {
        let Some(frames) = &self.frames else { return };
        if self.map.is_null() || heights.len() < self.bars * 2 {
            return;
        }
        let next = self.sequence + 1;
        let slot = self.heights + (next % u64::from(SLOTS)) as usize * self.bars * 2;
        // SAFETY: the slot and the sequence word lie inside the mapping, made
        // for exactly this layout in `setup`; the plugin only reads them
        unsafe {
            std::ptr::copy_nonoverlapping(heights.as_ptr(), self.map.add(slot), self.bars * 2);
            (*self.map.cast::<AtomicU64>()).store(next, Ordering::Release);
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

    #[test]
    fn status_says_why_frames_skip_the_plugin() {
        let missing = Path::new("/nonexistent/.cavawall.sock");
        let here = std::env::current_exe().unwrap();
        assert_eq!(Presence::Absent.describe(Some(missing)), "not loaded");
        assert!(Presence::Absent.describe(Some(&here)).starts_with("loaded since"), "a socket made after startup");
        assert_eq!(Presence::Closed.describe(Some(missing)), "unloaded");
        assert_eq!(Presence::Closed.describe(Some(&here)), "closed the connection", "still loaded, and no reason given");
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
