//! Starting over in place: this binary exec'd again with a changed
//! environment, the single-instance lock held across it

use super::*;

/// What a re-exec does with the CAVAWALL_OUTPUT pin
#[derive(Clone, Copy)]
pub enum Pin<'a> {
    Keep,
    Set(&'a str),
    Clear,
}

/// Kill and reap cava before replacing our image, because exec keeps the PID
/// and therefore keeps the children: the outgoing cava stays OUR child, the
/// incoming image has no handle on it and never waits for it, and nothing else
/// will ever collect it. Measured: eight bar-count changes left seven
/// <defunct> cava
///
/// SIGKILL rather than SIGTERM: cava owns no surface, no files and no cleanup
/// worth waiting on, and it has to be gone before the exec
/// Reap whatever children have exited: exec keeps them ours, so a zombie
/// would outlive the image that started it
pub fn reap_children() {
    // SAFETY: waitpid with a null status pointer only reaps
    while unsafe { libc::waitpid(-1, ptr::null_mut(), libc::WNOHANG) } > 0 {}
}

/// Become this program again: same pid, same argv, the environment carried
/// over with the pin applied and `set` added. Returns only if the exec failed
///
/// The new environment goes to execve rather than through set_var: GL driver
/// and notify threads may be alive here, and set_var under them is UB
pub fn exec_self(pin: Pin, set: &[(&str, &str)]) -> std::io::Error {
    // argv[0] before current_exe(): the service and `cavawall start` exec us
    // by absolute path, and after a `cargo install` over a running instance
    // /proc/self/exe reads back as "<path> (deleted)", which will not exec.
    // Both are checked for existence so neither can hand over a dead path;
    // the binary's own directory or PATH is the last resort, as for a bare name
    let program: Option<PathBuf> = env::args_os()
        .next()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.exists())
        .or_else(|| env::current_exe().ok().filter(|p| p.exists()))
        .or_else(cavawall::daemon);
    let args: Vec<CString> = env::args_os()
        .filter_map(|a| CString::new(a.as_os_str().as_bytes()).ok())
        .collect();
    // The lock goes through the exec open, so no moment passes without it
    let lock = startup::LOCK_FD.load(Ordering::Relaxed);
    let lock_text = lock.to_string();
    let handed = (lock >= 0).then_some(("CAVAWALL_LOCK_FD", lock_text.as_str()));
    // The next image is this instance carrying on, not a new start
    let pinned = if let Pin::Set(o) = pin { Some(("CAVAWALL_OUTPUT", o)) } else { None };
    let added: Vec<(&str, &str)> = std::iter::once(("CAVAWALL_REEXEC", "1")).chain(pinned).chain(handed).chain(set.iter().copied()).collect();
    let envs: Vec<CString> = env::vars_os()
        .filter(|(k, _)| {
            !added.iter().any(|(a, _)| k == a) && (matches!(pin, Pin::Keep) || k != "CAVAWALL_OUTPUT")
        })
        .map(|(k, v)| (k.into_vec(), v.into_vec()))
        .chain(added.iter().map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec())))
        .filter_map(|(mut kv, v)| {
            kv.push(b'=');
            kv.extend(v);
            CString::new(kv).ok()
        })
        .collect();
    let Some(prog) = program.and_then(|p| CString::new(p.into_os_string().into_vec()).ok()) else {
        return std::io::Error::new(std::io::ErrorKind::NotFound, "no path to this program");
    };
    let nul_terminated = |v: &[CString]| v.iter().map(|a| a.as_ptr()).chain([ptr::null()]).collect::<Vec<_>>();
    let (argv, envp) = (nul_terminated(&args), nul_terminated(&envs));
    close_on_exec();
    // SAFETY: flag changes on the lock's own descriptor, then the exec; every
    // pointer is a live CString and both arrays end in NULL
    unsafe {
        if lock >= 0 {
            libc::fcntl(lock, libc::F_SETFD, 0);
        }
        libc::execve(prog.as_ptr(), argv.as_ptr(), envp.as_ptr());
    }
    let err = std::io::Error::last_os_error();
    // Still this image: children it starts must not hold the lock open
    if lock >= 0 {
        // SAFETY: as above
        unsafe { libc::fcntl(lock, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    err
}

/// Every descriptor past stderr closes on exec. The GPU driver opens a render
/// node without O_CLOEXEC, so each re-exec otherwise carried one more into the
/// next image, holding whatever was imported through it (measured: four
/// reloads, seven open `renderD129`). Flagged rather than closed, so the
/// driver keeps working if the exec fails
fn close_on_exec() {
    // SAFETY: only flags descriptors; nothing is closed until the exec
    if unsafe { libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_CLOEXEC as libc::c_int) } == 0 {
        return;
    }
    // Before Linux 5.11: one at a time
    let Ok(fds) = fs::read_dir("/proc/self/fd") else { return };
    for fd in fds.flatten().filter_map(|e| e.file_name().to_str()?.parse::<libc::c_int>().ok()).filter(|&fd| fd > 2) {
        // SAFETY: F_SETFD on a descriptor that may have closed since the
        // listing only fails with EBADF
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
}
