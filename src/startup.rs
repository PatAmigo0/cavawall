//! Startup: config resolution through to the running event loop.

use super::*;

fn default_config_path() -> PathBuf {
    let dir = app_config::config_dir();
    let own = dir.join("config.toml");
    if own.exists() {
        return own;
    }
    // The inherited path is still honoured, so a config left where it was
    // keeps working
    let inherited = dir.with_file_name("wallpaper-cava").join("config.toml");
    if inherited.exists() {
        say!("using {}; move it to {} when convenient", inherited.display(), own.display());
        return inherited;
    }
    PathBuf::from("config.toml")
}

/// The lock's descriptor, which a re-exec keeps open for the next image
pub(crate) static LOCK_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// The lock a re-exec handed over in `CAVAWALL_LOCK_FD`, if that descriptor
/// is still this lock file: held all through the swap, never released
fn inherited_lock(path: &std::path::Path) -> Option<fs::File> {
    use std::os::unix::fs::MetadataExt as _;
    let fd: i32 = env::var("CAVAWALL_LOCK_FD").ok()?.parse().ok()?;
    // SAFETY: fstat fills the struct it is handed, for any descriptor number
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &raw mut st) } != 0 {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    if st.st_dev != meta.dev() || st.st_ino != meta.ino() {
        return None;
    }
    // SAFETY: the previous image opened it and passed it to this one alone
    let file = unsafe { <fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    // SAFETY: plain flag and lock calls on a descriptor this process owns.
    // Close-on-exec again, as only a re-exec hands it on; the lock is already
    // this descriptor's, so taking it again succeeds at once
    let ours = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0 && libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0 };
    ours.then_some(file)
}

/// Hold an exclusive lock for the process lifetime, or stand down
///
/// The lock lives on the descriptor, so the returned file must outlive the
/// process; closing it, including at exit, is what releases it
fn claim_single_instance() -> fs::File {
    let dir = env::var_os("XDG_RUNTIME_DIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let path = dir.join("cavawall.lock");
    if let Some(file) = inherited_lock(&path) {
        LOCK_FD.store(file.as_raw_fd(), std::sync::atomic::Ordering::Relaxed);
        return file;
    }
    let file = match fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path) {
        Ok(f) => f,
        Err(e) => {
            say!("{}: {e}", path.display());
            exit(1);
        }
    };
    // SAFETY: the descriptor is open and owned for the duration of the call
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        // The pid goes in the lock itself, so a wedged instance can still be
        // found when it has stopped answering the socket
        use std::io::Write as _;
        let _ = file.set_len(0);
        let _ = write!(&file, "{}", std::process::id());
        let _ = (&file).flush();
        LOCK_FD.store(file.as_raw_fd(), std::sync::atomic::Ordering::Relaxed);
        return file;
    }
    // Someone else owns the surface. 0, so a launcher reads it as stand-down;
    // a person at a terminal is told what is running and what to type
    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
        if unsafe { libc::isatty(2) } == 1 {
            let pid = fs::read_to_string(&path).unwrap_or_default();
            eprintln!(
                "cavawall is already running (pid {}).\n\
                 \n  cavawall status    what it is drawing\
                 \n  cavawall tune      edit this wallpaper's figure\
                 \n  cavawall reload    re-read the config\
                 \n  cavawall stop      clear and exit\
                 \n  cavawall help      everything else",
                pid.trim()
            );
        }
        exit(0);
    }
    say!("cannot lock {}", path.display());
    exit(1);
}

/// Bind the globals a wallpaper surface needs, waiting out a starting compositor
///
/// `registry_queue_init` snapshots the global list, so a late advertisement is
/// invisible until the registry is polled again
fn bind_shell(conn: &Connection) -> (GlobalList, EventQueue<AppState>, CompositorState, LayerShell) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (globals, queue) = registry_queue_init::<AppState>(conn)
            .unwrap_or_else(|e| fatal!("cannot read the compositor's globals: {e}"));
        let qh = queue.handle();
        match (
            CompositorState::bind(&globals, &qh),
            LayerShell::bind(&globals, &qh),
        ) {
            (Ok(compositor), Ok(layer_shell)) => {
                return (globals, queue, compositor, layer_shell)
            }
            _ if Instant::now() < deadline => sleep(Duration::from_millis(50)),
            (compositor, _) => {
                if compositor.is_err() {
                    fatal!("the compositor offers no wl_compositor");
                }
                fatal!("the compositor has no wlr-layer-shell, which cavawall draws with (Hyprland, Sway, river and niri have it; GNOME does not)");
            }
        }
    }
}

/// Give each curve still living in config.toml its own file.
///
/// Writes only what is missing, so it is a no-op once done and safe to repeat.
fn migrate_curves(dir: &std::path::Path, config: &app_config::Config) {
    #[derive(serde::Serialize)]
    struct Migrated<'a> {
        mode: &'static str,
        curve: &'a app_config::CurveConfig,
    }
    let Some(curves) = config.curves.as_ref() else { return };
    for (key, curve) in curves {
        let path = WallpaperConfig::path(dir, key);
        if path.exists() {
            continue;
        }
        let Ok(mut value) = toml::Value::try_from(Migrated { mode: "curve", curve }) else {
            continue;
        };
        app_config::round_floats(&mut value);
        let Ok(body) = toml::to_string(&value) else {
            continue;
        };
        if path.parent().is_some_and(|p| std::fs::create_dir_all(p).is_ok())
            && std::fs::write(&path, body).is_ok()
        {
            say!("migrated curve {key} to {}", path.display());
        }
    }
}

/// Bytes malloc has handed out and not had back, mapped chunks included
fn heap_in_use() -> usize {
    // SAFETY: mallinfo2 only reads the allocator's own counters
    let m = unsafe { libc::mallinfo2() };
    m.uordblks + m.hblkhd
}

/// Some wallpaper has a file of its own
fn any_wallpaper_settings(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir.join("wallpapers"))
        .is_ok_and(|entries| entries.flatten().any(|e| e.path().extension().is_some_and(|x| x == "toml")))
}

/// A wallpaper's or a path's own palette with every stop that will not parse
/// dropped, each named; None when nothing is left of it, so it inherits
fn usable_palette(palette: Option<&Palette>, what: &str) -> Option<Vec<ConfigColor>> {
    let stops: Vec<ConfigColor> = palette?
        .0
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            let ok = app_config::try_color_from_hex(c.hex(), 1.0).is_some();
            if !ok {
                say!("{what}: colour {} = {:?} is not a colour; dropped", i + 1, c.hex());
            }
            ok
        })
        .map(|(_, c)| c.clone())
        .collect();
    (!stops.is_empty()).then_some(stops)
}

/// The daemon's arguments: none, or `--config <path>`. None is the default
/// config
fn config_arg(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<Option<PathBuf>, &'static str> {
    match (args.next(), args.next(), args.next()) {
        (None, _, _) => Ok(None),
        (Some(flag), Some(path), None) if flag == "--config" => {
            if path.is_empty() { Err("--config was given an empty path") } else { Ok(Some(PathBuf::from(path))) }
        }
        _ => Err("--config takes one path"),
    }
}

pub(crate) fn run() {
    dispatch();
    let config_filename = match config_arg(env::args_os().skip(1)) {
        Ok(path) => path.unwrap_or_else(default_config_path),
        Err(e) => {
            say!("{e}");
            exit(2);
        }
    };
    // Before cava is spawned, so a duplicate costs nothing
    let _instance = claim_single_instance();
    // After the lock: a second instance, which stands down at once, must not
    // rotate the running one's log away from under it
    cavawall::log::init();
    say!("starting, version {}, config {}", env!("CARGO_PKG_VERSION"), config_filename.display());
    // Shut down cleanly on SIGTERM so the surface can be cleared first. A hard
    // kill leaves the last frame burnt into the background: the layer surface
    // goes away, but Hyprland does not reliably repaint underneath it, so a
    // frozen strip of bars stays on the wallpaper until something else forces a
    // redraw. Anything that stops this process (a session manager, a
    // fullscreen watcher) should therefore use SIGTERM, not SIGKILL
    unsafe {
        libc::signal(libc::SIGTERM, on_terminate as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_terminate as *const () as libc::sighandler_t);
    }

    // A typo in a hand-edited file is the likeliest failure here: said with
    // the file, line and column toml reports, then exit 1, never a panic
    let config_str = fs::read_to_string(&config_filename)
        .unwrap_or_else(|e| fatal!("cannot read {}: {e}", config_filename.display()));
    let config: Config = toml::from_str(&config_str)
        .unwrap_or_else(|e| fatal!("{}: {e}", config_filename.display()));
    cavawall::notify::configure(config.notify.as_ref());
    // Before the first EGL call, which is when the loader reads it. An
    // explicit variable in the environment wins
    if let Some(driver) = config.general.gl_driver.as_deref() {
        let file = match driver {
            "nvidia" => Some("10_nvidia.json"),
            "mesa" => Some("50_mesa.json"),
            other => {
                say!("unknown gl_driver {other:?}: nvidia or mesa; loading every driver");
                None
            }
        };
        let path = file.map(|f| PathBuf::from("/usr/share/glvnd/egl_vendor.d").join(f));
        match path {
            Some(p) if !p.exists() => say!("gl_driver = {driver:?}, but {} is not installed; loading every driver", p.display()),
            // SAFETY: no thread exists yet; the first notify spawns one below
            Some(p) if env::var_os("__EGL_VENDOR_LIBRARY_FILENAMES").is_none() => unsafe { env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", p) },
            _ => {}
        }
    }
    // Where the palette and the wallpaper come from, before either is read
    let scheme = config.scheme.as_ref();
    scheme::configure_colours(scheme.and_then(|s| s.source.as_deref()), scheme.and_then(|s| s.path.as_deref()));
    cavawall::wallpaper::configure(config.wallpaper.as_ref());
    // Taken before any notify, whose waiter thread would make remove_var unsound
    let reexeced = env::var_os("CAVAWALL_REEXEC").is_some();
    // This start follows one that compiled the shaders, so they come from the
    // driver's cache now; see COMPILER_KEPT
    let warm = env::var_os("CAVAWALL_WARM").is_some();
    // SAFETY: no thread exists yet
    unsafe {
        env::remove_var("CAVAWALL_REEXEC");
        env::remove_var("CAVAWALL_WARM");
        env::remove_var("CAVAWALL_LOCK_FD");
    }
    if let Some(crash) = cavawall::log::previous_crash() {
        say!("the previous instance crashed: {crash}");
        cavawall::notify::send(NotifyEvent::Crash, "the previous run crashed. `cavawall log last-exit` says how");
    }
    if !reexeced {
        cavawall::notify::send(NotifyEvent::Start, "started");
    }
    // Colours are checked here, once, so a typo is a message naming the key
    // rather than a panic wherever the value is first used
    for (key, colour) in config.colors.iter().map(|(k, c)| (format!("colors.{k}"), c)).chain(std::iter::once((
        "general.background_color".to_owned(),
        &config.general.background_color,
    ))) {
        if app_config::try_color_from_hex(colour.hex(), 1.0).is_none() {
            fatal!("{}: {key} = {:?} is not a colour; write it as \"#rrggbb\"", config_filename.display(), colour.hex());
        }
    }
    // The bar count is startup-only: it is written into the spawned cava's
    // config and sizes the instance buffers, so a change re-execs
    let follow_bars = config.scheme.as_ref().and_then(|s| s.bars).unwrap_or(false);
    // One read of the wallpaper answers both questions asked of it: which
    // per-wallpaper file applies, and how the image crops onto the output
    // A bare file name's parent is "", which nothing can watch
    let config_dir = config_filename
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
    // Read unconditionally: a per-wallpaper file may choose the figure, so the
    // key is needed before the mode is
    let wallpaper = curve::current_wallpaper().and_then(|w| curve::describe(&w));
    let curve_key = wallpaper.as_ref().map(|(key, _)| key.clone());
    migrate_curves(&config_dir, &config);
    // One wallpaper's typo must not stop the visualiser: said, and skipped
    let per_wallpaper = curve_key.as_ref().and_then(|key| {
        WallpaperConfig::load(&config_dir, key).unwrap_or_else(|e| {
            say!("{e}; drawing config.toml's defaults on this wallpaper");
            None
        })
    });
    // CAVAWALL_OUTPUT wins over the config file, and is how an external
    // watcher moves the visualiser between monitors: it relaunches with this
    // set, so argv stays exactly [binary]. The launcher, the shell toggle and
    // that watcher all identify this process by an EXACT argv match, so a flag
    // here breaks all three at once
    //
    // Unset, with no preferred_output, means choose automatically
    let pinned_output = env::var("CAVAWALL_OUTPUT")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| config.general.preferred_output.clone());
    // Off on this wallpaper: nothing below is wanted, cava, GL and the
    // surface included
    if per_wallpaper.as_ref().is_some_and(WallpaperConfig::is_disabled) {
        dormant::run(config_filename, config_dir, curve_key, pinned_output);
    }
    let configured_mode = per_wallpaper
        .as_ref()
        .and_then(|w| w.mode)
        .or(config.general.mode)
        .unwrap_or_default();
    // cava's rate, so startup-only like the bar count; cava refuses 0
    let (framerate, framerate_from) = match per_wallpaper.as_ref().and_then(|w| w.framerate) {
        Some(n) => (n.clamp(1, 360), "wallpaper"),
        None => (config.general.framerate, "config"),
    };
    let bars_config = per_wallpaper
        .as_ref()
        .and_then(|w| w.bars.as_ref())
        .map_or_else(|| config.bars.clone(), |o| o.apply(&config.bars));
    let circle_config = per_wallpaper
        .as_ref()
        .and_then(|w| w.circle.as_ref())
        .or(config.circle.as_ref());
    let legacy_curves: HashSet<String> = config.curves.iter().flat_map(|m| m.keys().cloned()).collect();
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
    // An odd stereo count asks cava's layout for one bar more, which is
    // worked out and dropped
    let audio = crate::audio::Audio::new(crate::audio::settings(&config, framerate, cava_bars), config.general.audio_source.as_deref())
        .unwrap_or_else(|e| fatal!("{e}"));
    // The one failure a person meets by running this outside a Wayland
    // session: a message, not a panic
    let conn = Connection::connect_to_env()
        .unwrap_or_else(|e| fatal!("cannot reach a Wayland compositor ({e}); is WAYLAND_DISPLAY set?"));
    let (globals, mut event_queue, compositor, layer_shell) = bind_shell(&conn);
    let qh = event_queue.handle();
    let poll = Poll::new().unwrap_or_else(|e| fatal!("cannot start the event loop: {e}"));
    let surface = compositor.create_surface(&qh);
    let layer_surface = layer_shell.create_layer_surface(
        &qh,
        surface.clone(),
        Layer::Bottom,
        Some("cavawall"),
        None,
    );
    // Empty input region: a wallpaper must never accept pointer input
    //
    // The default region is the whole surface, which takes pointer focus
    // across the screen. This surface never calls set_cursor, and a Wayland
    // cursor keeps whatever shape the focused surface last asked for, so the
    // I-beam from a terminal survives onto an empty workspace
    //
    // Parking does not help: a parked surface stays mapped and keeps its
    // region. set_input_region has copy semantics, so the wl_region may drop
    // right after the commit
    let input_region = Region::new(&compositor).ok();
    if let Some(r) = &input_region {
        layer_surface.set_input_region(Some(r.wl_region()));
    }
    // -1, not the default 0. Zero means "reserve nothing, but stay inside the
    // area other layers have reserved", so any bar with an exclusive zone
    // shifts and shrinks the wallpaper: on a 1920-wide output with a bar, this
    // surface was placed at x=25 and ran 25px off the right edge. -1 means
    // "ignore exclusive zones", which is what a wallpaper wants - it belongs
    // to the output, not to whatever is left over
    layer_surface.set_exclusive_zone(-1);
    layer_surface.set_size(256, 256);
    layer_surface.set_anchor(Anchor::TOP);
    surface.commit();
    drop(input_region);
    egl.bind_api(egl::OPENGL_API)
        .unwrap_or_else(|e| fatal!("EGL has no desktop OpenGL API ({e}); is the GPU driver's EGL installed?"));
    let egl_display = unsafe { egl.get_display(conn.display().id().as_ptr().cast::<std::ffi::c_void>()) }
        .unwrap_or_else(|| fatal!("EGL has no display for this Wayland connection"));
    egl.initialize(egl_display).unwrap_or_else(|e| fatal!("EGL will not initialise ({e})"));
    // Colour only. Occluders live in a texture filled once per configure, so
    // there is no stencil or depth buffer to allocate, clear or scan out beside
    // every frame
    const ATTRIBUTES: [i32; 9] = [
        egl::RED_SIZE,
        8,
        egl::GREEN_SIZE,
        8,
        egl::BLUE_SIZE,
        8,
        egl::ALPHA_SIZE,
        8,
        egl::NONE,
    ];

    let egl_config = egl
        .choose_first_config(egl_display, &ATTRIBUTES)
        .ok()
        .flatten()
        .unwrap_or_else(|| fatal!("EGL offers no 8-bit RGBA config"));
    // 4.3 is the floor: the shaders are `#version 430 core` and index SSBOs.
    // 4.5 adds direct state access, which draw() uses when it is there, so the
    // higher version is asked for first and 4.3 answers everything else
    const fn context_attributes(minor: i32) -> [i32; 7] {
        [
            egl::CONTEXT_MAJOR_VERSION,
            4,
            egl::CONTEXT_MINOR_VERSION,
            minor,
            egl::CONTEXT_OPENGL_PROFILE_MASK,
            egl::CONTEXT_OPENGL_CORE_PROFILE_BIT,
            egl::NONE,
        ]
    }
    let egl_context = [6, 5, 4, 3]
        .into_iter()
        .find_map(|minor| {
            egl.create_context(egl_display, egl_config, None, &context_attributes(minor)).ok()
        })
        .unwrap_or_else(|| fatal!("the GPU driver gives no OpenGL 4.3 core context, which cavawall needs"));

    let wl_egl_surface = WlEglSurface::new(surface.id(), 256, 256)
        .unwrap_or_else(|e| fatal!("cannot create the EGL window ({e})"));
    let egl_surface = unsafe {
        egl.create_window_surface(
            egl_display,
            egl_config,
            wl_egl_surface.ptr() as egl::NativeWindowType,
            None,
        )
    }
    .unwrap_or_else(|e| fatal!("cannot create the EGL surface ({e})"));
    egl.make_current(
        egl_display,
        Some(egl_surface),
        Some(egl_surface),
        Some(egl_context),
    )
    .unwrap_or_else(|e| fatal!("cannot make the GL context current ({e})"));
    // The compositor paces this surface with frame callbacks, which is the
    // only pacing a layer surface should have. The default interval of 1 adds
    // the driver's own wait for vsync on top of that, inside every swap.
    // Applies to the surface bound to the current context, so it goes after
    // make_current
    if egl.swap_interval(egl_display, 0).is_err() && debug_enabled() {
        say!("swap interval unchanged, frames pace on vsync too");
    }
    // Null for what the driver lacks: gl asks for every function it knows,
    // and a driver missing one never called must not stop the start
    gl::load_with(|name| egl.get_proc_address(name).map_or(std::ptr::null(), |f| f as *const std::ffi::c_void));
    // CStr, not CString::from_raw: glGetString returns a pointer into the
    // driver's static string table and from_raw claims ownership, which would
    // free a block Rust never allocated. A null returns None
    let version = unsafe {
        let data = gl::GetString(gl::VERSION);
        if data.is_null() {
            std::borrow::Cow::Borrowed("unknown")
        } else {
            CStr::from_ptr(data.cast()).to_string_lossy()
        }
    };

    say!("OpenGL {version}");
    // Immutable buffer storage, and so a persistent mapping, is core from 4.4.
    // The driver decides that, not the build, so it is read from the context
    // that was granted
    let persistent = unsafe {
        let (mut major, mut minor) = (0, 0);
        gl::GetIntegerv(gl::MAJOR_VERSION, &raw mut major);
        gl::GetIntegerv(gl::MINOR_VERSION, &raw mut minor);
        let ok = major > 4 || (major == 4 && minor >= 4);
        if debug_enabled() {
            say!("GL {major}.{minor}, persistent height ring {}", if ok { "on" } else { "off" });
        }
        ok
    };
    say!("EGL {}", egl.version());
    // Resolved once, here, and carried into AppState. draw() then only matches
    // on the stored Option, so a frame costs a null check - no env lookup and
    // no eglGetProcAddress. Reporting the same value that gets used, rather
    // than resolving a second time, keeps one source of truth for it
    let swap_damage = load_swap_with_damage(egl_display);
    if debug_enabled() {
        say!(
            "swap-with-damage {}",
            if swap_damage.is_some() {
                "available"
            } else {
                "MISSING - every frame will declare the whole surface"
            }
        );
    }
    let mut mode = configured_mode;
    let mut curve_paths: Vec<curve::PathSpec> = Vec::new();
    let mut path_ssbo: u32 = 0;
    let mut width_ssbo: u32 = 0;
    let mut palette_ssbo: u32 = 0;
    let mut occluders: Vec<curve::Occluder> = Vec::new();
    let mut common_mask = 0u16;
    let mut curve_fit = FitMode::default();
    let mut curve_image: Option<(u32, u32)> = None;
    // A curve is authored against ONE wallpaper. If the current one has no
    // entry, fall back to bars rather than draw a ridge traced from a
    // different image - which is the whole point of keying them
    if mode == Mode::Curve && active_curve.is_none() {
        mode = Mode::Bars;
    }
    // The wallpaper's own palette wins over [colors], and each curve path may
    // carry one more. Ordered once and kept: a live re-resolve reuses these
    // exact Vecs rather than walking a HashMap again, which would be free to
    // hand back a different order and silently reshuffle the gradient
    let wallpaper_file = || format!("wallpapers/{}.toml", curve_key.as_deref().unwrap_or_default());
    let own_palette = usable_palette(per_wallpaper.as_ref().and_then(|w| w.colors.as_ref()), &wallpaper_file());
    let palette_from = if own_palette.is_some() { "wallpaper" } else { "config" };
    let mut palettes = vec![own_palette.unwrap_or_else(|| ordered_stops(&config.colors))];
    if palettes[0].is_empty() {
        fatal!("{}: [colors] needs at least one stop to build a gradient from", config_filename.display());
    }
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
                points: pts.iter().filter(|p| app_config::usable_point(p)).map(point).collect(),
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
        common_mask = curve_paths
            .iter()
            .filter(|p| p.controls.len() >= 2)
            .fold(u16::MAX, |m, p| m & p.mask);
        if curve_paths.iter().all(|p| p.controls.len() < 2) {
            common_mask = 0;
        }
        curve_fit = cfg.fit.unwrap_or_default();
        curve_image = wallpaper.as_ref().and_then(|(_, size)| *size);
        if curve_image.is_none() && debug_enabled() {
            say!("wallpaper size unreadable, treating it as output-shaped");
        }
    }
    let path_palettes = palettes.len() > 1;
    let palette_slots = app_config::palette_slots(&palettes.iter().map(Vec::len).collect::<Vec<_>>());
    let circle = CircleGeom::from_config(circle_config);
    // Rounding and the reveal are compiled in only when used, so a config
    // without them runs the exact shaders it always did
    let radius = bars_config.radius.unwrap_or(0.0).clamp(0.0, 0.5);
    let round = radius > 0.0 && mode != Mode::Circle;
    let reveal_mix = bars_config.reveal.unwrap_or(0.0).clamp(0.0, 1.0);
    let reveal_image = curve_key
        .as_deref()
        .filter(|_| reveal_mix > 0.0)
        .and_then(|key| fs::read(config_dir.join("wallpapers").join(format!("{key}.reveal.qoi"))).ok())
        .and_then(|bytes| cavawall::qoi::decode(&bytes));
    if reveal_mix > 0.0 && reveal_image.is_none() {
        say!("reveal is set but wallpapers/<key>.reveal.qoi will not read; drawing the gradient");
    }
    let reveal_size = reveal_image.as_ref().map(|i| (i.width, i.height));
    // Styles likewise: each is a variant, compiled in only when set
    let mirror = bars_config.mirror.unwrap_or(false) && mode != Mode::Circle;
    let blocks = bars_config.blocks.unwrap_or(0).min(256);
    let along_row = bars_config.gradient == Some(GradientAxis::Row);
    let pulse = bars_config.reveal_pulse.unwrap_or(false) && reveal_image.is_some();
    // Finishes that would do nothing per pixel at their defaults are left
    // out: a matte of 0, an opacity of 1, an alpha ramp from 1 to 1, and an
    // occluder test on a curve with no occluders
    let matte = bars_config.matte.unwrap_or(0.0).clamp(0.0, 1.0) > 0.0;
    let opacity = bars_config.opacity.unwrap_or(1.0).clamp(0.0, 1.0) < 1.0;
    let ramp = mode != Mode::Bars && !(circle.inner_alpha >= 1.0 && circle.outer_alpha >= 1.0);
    let occlude = !occluders.is_empty();
    let mut defines = String::new();
    for (on, name) in [
        (round, "ROUND"),
        (reveal_image.is_some(), "REVEAL"),
        (mirror, "MIRROR"),
        (blocks > 0, "BLOCKS"),
        (along_row, "GRADIENT_ROW"),
        (pulse, "REVEAL_PULSE"),
        (matte, "MATTE"),
        (opacity, "OPACITY"),
        (ramp, "RAMP"),
        (occlude, "OCCLUDE"),
        (path_palettes, "PATH_PALETTES"),
    ] {
        if on {
            defines.push_str("#define ");
            defines.push_str(name);
            defines.push('\n');
        }
    }
    let compiling = heap_in_use();
    let shader_program = build_program(mode, &defines);
    // On Hyprland with the plugin loaded, it draws and this surface is never
    // shown; the program stays built, so the surface can take over
    let plugin_socket = plugin::socket_path();
    let plugin_off = if config.general.plugin == Some(false) {
        Some("[general] plugin = false")
    } else if std::env::var_os("CAVAWALL_PLUGIN").is_some_and(|v| v == "0") {
        Some("CAVAWALL_PLUGIN=0")
    } else {
        None
    };
    let (link, plugin_presence) = match (plugin_off, &plugin_socket) {
        (Some(why), _) => (None, plugin::Presence::Off(why)),
        (None, None) => (None, plugin::Presence::Elsewhere),
        (None, Some(socket)) => plugin::open(socket),
    };
    if let plugin::Presence::Refused(e) = &plugin_presence {
        say!("the Hyprland plugin will not answer ({e}); drawing on the surface");
    }
    let es_sources = link.as_ref().map(|_| {
        say!("drawing through the Hyprland plugin");
        let (vertex, fragment) = shader_sources(mode);
        (plugin::es_source(vertex, &defines, true), plugin::es_source(fragment, &defines, false))
    });
    let mut compiler_kept = heap_in_use().saturating_sub(compiling);
    let mut quad_vbo = 0;
    let mut height_vbo = 0;
    let mut vao = 0;
    let mut gradient_colors_ssbo = 0;
    let ring: Option<HeightRing>;
    // Followed only when some stop takes a role from it: a new scheme moves
    // no other
    let follow_colors = config.scheme.as_ref().and_then(|s| s.colors).unwrap_or(false)
        && palettes.iter().flatten().any(ConfigColor::has_role);
    let initial_rgba: Vec<Vec<[f32; 4]>> = {
        let live = if follow_colors { scheme::colours() } else { None };
        palettes.iter().map(|p| resolve_stops(p, live.as_ref())).collect()
    };
    debug_palette(
        if follow_colors { "initial (live)" } else { "initial (static)" },
        &initial_rgba[0],
    );
    if path_palettes && debug_enabled() {
        say!("{} paths draw in palettes of their own", palettes.len() - 1);
    }
    let buffer_data = gradient_buffer(&initial_rgba);
    // One watch over all three files and the plugin's socket, so a frame
    // costs one read. A palette is re-uploaded in place; a bar count, a
    // wallpaper or the plugin loading re-execs
    //
    // The wallpaper is watched whenever any wallpaper has settings of its own,
    // whatever this one draws: a per-wallpaper file can pick the figure, so
    // moving onto or off one of them can change everything
    let watch = scheme::Watch::new(
        follow_colors,
        bars_follow_shell,
        !legacy_curves.is_empty() || any_wallpaper_settings(&config_dir),
        plugin_socket.as_deref().filter(|_| plugin_off.is_none()),
    );

    // Sized from the bar count, which cannot change without a re-exec, so both
    // are allocated once here rather than on every frame
    // cava's frame IS the vertex buffer: two bytes a bar, straight from the
    // pipe to the GPU with nothing in between
    let cava_buffer = vec![0u8; bar_count as usize * 2].into_boxed_slice();
    let prev_frame = cava_buffer.clone();
    let frame_bytes = std::mem::size_of_val(&*cava_buffer) as GLsizeiptr;
    let (bar_width, bar_stride) = bar_geometry(bar_count, bars_config.gap);
    let bars_at = BarPlacement::from_config(&bars_config);
    let damage_shape = DamageShape {
        down: bars_at.down,
        mirror,
        radius: if round { radius } else { 0.0 },
        whole_bar: pulse,
    };
    // Premultiplied, as the compositor reads the surface
    let background_color = {
        let [r, g, b, a] = array_from_config_color(&config.general.background_color);
        [r * a, g * a, b * a, a]
    };

    unsafe {
        gl::GenVertexArrays(1, &raw mut vao);
        gl::BindVertexArray(vao);
        gl::GenBuffers(1, &raw mut quad_vbo);
        gl::GenBuffers(1, &raw mut height_vbo);
        gl::GenBuffers(1, &raw mut gradient_colors_ssbo);
        gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, gradient_colors_ssbo);
        gl::BufferData(
            gl::SHADER_STORAGE_BUFFER,
            buffer_data.len() as GLsizeiptr,
            buffer_data.as_ptr().cast::<ffi::c_void>(),
            gl::STATIC_DRAW,
        );
        gl::BindBufferBase(gl::SHADER_STORAGE_BUFFER, 0, gradient_colors_ssbo);
        gl::BindBuffer(gl::SHADER_STORAGE_BUFFER, 0);
        // Attribute 0: the quad itself, uploaded once and never touched again
        gl::BindBuffer(gl::ARRAY_BUFFER, quad_vbo);
        gl::BufferData(
            gl::ARRAY_BUFFER,
            std::mem::size_of_val(&UNIT_QUAD) as GLsizeiptr,
            UNIT_QUAD.as_ptr().cast(),
            gl::STATIC_DRAW,
        );
        gl::VertexAttribPointer(0, 2, gl::FLOAT, gl::FALSE, 8, std::ptr::null());
        gl::EnableVertexAttribArray(0);

        // Attribute 1: one height per bar. The divisor is what makes it
        // per-instance rather than per-vertex, and is the whole trick
        gl::BindBuffer(gl::ARRAY_BUFFER, height_vbo);
        ring = if persistent { HeightRing::map(frame_bytes) } else { None };
        if ring.is_none() {
            // A failed mapping leaves immutable storage behind, which cannot
            // be respecified: start over on a fresh name
            gl::DeleteBuffers(1, &raw const height_vbo);
            gl::GenBuffers(1, &raw mut height_vbo);
            gl::BindBuffer(gl::ARRAY_BUFFER, height_vbo);
            gl::BufferData(gl::ARRAY_BUFFER, frame_bytes, std::ptr::null(), gl::DYNAMIC_DRAW);
        }
        gl::VertexAttribPointer(1, 1, gl::UNSIGNED_SHORT, gl::TRUE, 2, std::ptr::null());
        gl::EnableVertexAttribArray(1);
        gl::VertexAttribDivisor(1, 1);

        // Render state that never changes, set once instead of per frame.
        // Only clear_and_exit and reexec undo any of it, both on the way out
        //
        // Rests on nothing else binding a vertex array or a program;
        // reload_colors touches only SHADER_STORAGE_BUFFER and resets it.
        // ARRAY_BUFFER is left to draw(), where it is load-bearing
        gl::UseProgram(shader_program);
        // Bar geometry is a pair of constants now, not a buffer full of
        // coordinates. Set once; neither can change without a re-exec
        match mode {
            Mode::Bars => {
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"BarWidth".as_ptr()),
                    bar_width,
                );
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"Stride".as_ptr()),
                    bar_stride,
                );
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"Grow".as_ptr()),
                    if bars_at.down { -1.0 } else { 1.0 },
                );
            }
            Mode::Curve => {
                // Created empty and bound. Bars cannot be built until a surface
                // exists - their normals and their crop both depend on the
                // output's shape - and configure() fills these before any draw
                gl::GenBuffers(1, &raw mut path_ssbo);
                gl::GenBuffers(1, &raw mut width_ssbo);
                if path_palettes {
                    gl::GenBuffers(1, &raw mut palette_ssbo);
                }
                // One bar of nothing until then, so the warm-up draw below
                // reads real buffers
                upload_bars(&[curve::Bar::default()], path_ssbo, width_ssbo, (palette_ssbo, &palette_slots));
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"InnerAlpha".as_ptr()),
                    circle.inner_alpha,
                );
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"OuterAlpha".as_ptr()),
                    circle.outer_alpha,
                );
            }
            Mode::Circle => {
                // A slot is one bar plus one gap, and the circle closes, so
                // there are as many gaps as bars - not bars - 1 as on a line
                let step = std::f32::consts::TAU / bar_count as f32;
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"AngleStep".as_ptr()),
                    step,
                );
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"AngularHalf".as_ptr()),
                    step / (1.0 + bars_config.gap) * 0.5,
                );
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"InnerRadius".as_ptr()),
                    circle.inner_radius,
                );
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"RadialSpan".as_ptr()),
                    1.0 - circle.inner_radius,
                );
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"InnerAlpha".as_ptr()),
                    circle.inner_alpha,
                );
                gl::Uniform1f(
                    gl::GetUniformLocation(shader_program, c"OuterAlpha".as_ptr()),
                    circle.outer_alpha,
                );
            }
        }
        if round {
            gl::Uniform1f(gl::GetUniformLocation(shader_program, c"Radius".as_ptr()), radius);
        }
        if blocks > 0 {
            gl::Uniform1f(gl::GetUniformLocation(shader_program, c"Blocks".as_ptr()), blocks as f32);
        }
        if along_row {
            gl::Uniform1f(gl::GetUniformLocation(shader_program, c"InvCount".as_ptr()), 1.0 / bar_count as f32);
        }
        // Taken by value: the pixels are freed once GL has its copy, where a
        // local of this function would live as long as the process
        if let Some(img) = reveal_image {
            // Unit 1; unit 0 is the occluder mask's. Filtered, since the image
            // is scaled onto the output; clamped, so the crop never wraps
            let mut texture = 0u32;
            gl::GenTextures(1, &raw mut texture);
            gl::ActiveTexture(gl::TEXTURE1);
            gl::BindTexture(gl::TEXTURE_2D, texture);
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
            gl::Uniform1i(gl::GetUniformLocation(shader_program, c"Reveal".as_ptr()), 1);
            gl::Uniform1f(gl::GetUniformLocation(shader_program, c"RevealMix".as_ptr()), reveal_mix);
        }
        gl::Enable(gl::BLEND);
        // The compositor reads the surface as premultiplied: colour takes the
        // fragment's alpha, and alpha adds up rather than squaring
        gl::BlendFuncSeparate(gl::SRC_ALPHA, gl::ONE_MINUS_SRC_ALPHA, gl::ONE, gl::ONE_MINUS_SRC_ALPHA);
        gl::ClearColor(
            background_color[0],
            background_color[1],
            background_color[2],
            background_color[3],
        );
    }

    // The finish is the same in all three modes, so these three are looked up
    // and set the same way whichever program is bound
    let matte_color_location =
        unsafe { gl::GetUniformLocation(shader_program, c"MatteColor".as_ptr()) };
    let matte_location = unsafe { gl::GetUniformLocation(shader_program, c"Matte".as_ptr()) };
    unsafe {
        let mean = palette_mean(&initial_rgba[0]);
        gl::Uniform3f(matte_color_location, mean[0], mean[1], mean[2]);
        gl::Uniform1f(matte_location, bars_config.matte.unwrap_or(0.0).clamp(0.0, 1.0));
        gl::Uniform1f(
            gl::GetUniformLocation(shader_program, c"Opacity".as_ptr()),
            bars_config.opacity.unwrap_or(1.0).clamp(0.0, 1.0),
        );
    }
    let aspect_location =
        unsafe { gl::GetUniformLocation(shader_program, c"Aspect".as_ptr()) };
    let surface_px_location =
        unsafe { gl::GetUniformLocation(shader_program, c"SurfacePx".as_ptr()) };
    let output_px_location =
        unsafe { gl::GetUniformLocation(shader_program, c"OutputPx".as_ptr()) };
    let reveal_map_location =
        unsafe { gl::GetUniformLocation(shader_program, c"RevealMap".as_ptr()) };
    let path_scale_location =
        unsafe { gl::GetUniformLocation(shader_program, c"PathScale".as_ptr()) };
    let path_offset_location =
        unsafe { gl::GetUniformLocation(shader_program, c"PathOffset".as_ptr()) };
    // The occluder mask. Curve bars sample it on unit 0 whatever happens, so a
    // curve without occluders still gets one texel of zero: a test that never
    // hides anything, where an unbound sampler would be undefined
    let mask = (mode == Mode::Curve).then(|| {
        // SAFETY: a context is current and nothing else uses texture unit 0
        unsafe {
            let mut texture = 0u32;
            gl::GenTextures(1, &raw mut texture);
            gl::ActiveTexture(gl::TEXTURE0);
            gl::BindTexture(gl::TEXTURE_2D, texture);
            // Integer textures cannot be filtered, and a filtered one is
            // incomplete: nearest in both directions, no mipmaps
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as i32);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as i32);
            gl::TexImage2D(
                gl::TEXTURE_2D,
                0,
                gl::R16UI as i32,
                1,
                1,
                0,
                gl::RED_INTEGER,
                gl::UNSIGNED_SHORT,
                [0u16].as_ptr().cast(),
            );
            gl::Uniform1i(gl::GetUniformLocation(shader_program, c"Occluders".as_ptr()), 0);
            let compiling = heap_in_use();
            let pass = (!occluders.is_empty()).then(|| MaskPass::new(texture));
            compiler_kept += heap_in_use().saturating_sub(compiling);
            // The pass's constructor bound its own VAO and buffer
            gl::UseProgram(shader_program);
            gl::BindVertexArray(vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, height_vbo);
            pass
        }
    }).flatten();
    // The driver compiles once more at the first draw, for the state the
    // program draws under. One instance into the bootstrap surface, never
    // presented, has that happen here as well
    let compiling = heap_in_use();
    // SAFETY: a context is current and every buffer either program reads exists
    unsafe {
        if let Some(pass) = &mask {
            let nothing = [curve::MaskVertex { pos: [0.0; 2], bit: 0 }; 3];
            pass.rasterise(&nothing, (1, 1), ([1.0; 2], [0.0; 2]), (shader_program, vao));
            gl::BindBuffer(gl::ARRAY_BUFFER, height_vbo);
        }
        gl::DrawArraysInstancedBaseInstance(gl::TRIANGLE_STRIP, 0, 4, 1, 0);
        gl::Finish();
    }
    compiler_kept += heap_in_use().saturating_sub(compiling);
    // Nothing compiles from here on. Mesa frees its GLSL built-ins on this,
    // 5.7 MB of heap that stayed for the whole run
    let compiled = heap_in_use();
    // SAFETY: a context is current; the call is only a hint to the driver
    unsafe { gl::ReleaseShaderCompiler() };
    compiler_kept = compiler_kept.saturating_sub(compiled.saturating_sub(heap_in_use()));
    // A GPU driver keeps its shader compiler in memory once it has run: 46 MB
    // of heap and 14 MB mapped on NVIDIA, against 11 MB of anonymous memory in
    // all for a start whose programs came from the driver's shader cache. A
    // start that compiled therefore hands over to a fresh image, which finds
    // them in that cache now. Once: a driver with no cache compiles again
    const COMPILER_KEPT: usize = 16 << 20;
    if debug_enabled() {
        say!("compiling the shaders kept {} KB{}", compiler_kept >> 10, if warm { ", after a restart for the cache" } else { "" });
    }
    if compiler_kept > COMPILER_KEPT && !warm {
        say!("the GPU driver kept {} MB after compiling the shaders; starting again from its shader cache", compiler_kept >> 20);
        // A driver writes its cache from a thread exec would cut off; EGL's
        // teardown waits for it
        let _ = egl.make_current(egl_display, None, None, None);
        let _ = egl.terminate(egl_display);
        fatal!("cannot start again: {}", exec_self(Pin::Keep, &[("CAVAWALL_WARM", "1")]));
    }

    // Opt-in: with the policy at ignore, Hyprland's socket is never opened.
    // The first reading comes before the first placement, so an instance
    // started under a game does not flash onto its monitor first
    let on_fullscreen = config.general.on_fullscreen.unwrap_or_default();
    let hypr_events = (on_fullscreen != FullscreenPolicy::Ignore).then(hypr::events).flatten();
    let covered = hypr_events.as_ref().and_then(|_| hypr::covered()).unwrap_or_default();

    let audio_fd = audio.fd().unwrap_or_else(|e| fatal!("cannot watch the audio source ({e})"));
    let mut simple_window = AppState {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        width: 256,
        height: 256,
        layer_shell,
        layer_surface,
        surface,
        fresh: false,
        wl_egl_surface,
        egl_surface,
        egl_config,
        egl_context,
        egl_display,
        height_vbo,
        bar_count,
        audio,
        gradient_colors_ssbo,
        palettes: palettes.into_boxed_slice(),
        palette_slots: palette_slots.into_boxed_slice(),
        palette_ssbo,
        palette_from,
        follow_colors,
        watch,
        prev_frame,
        cava_buffer,
        bar_width,
        bar_stride,
        damage_map: DamageMap::new(bar_count, bar_width, bar_stride, (256, 256), damage_shape),
        damage_shape,
        // Every change counts until a configure says how big a pixel is
        pixel_step: 1,
        frame_bytes,
        swap_damage,
        force_full_damage: true,
        bars_at,
        mode,
        circle,
        curve_paths: curve_paths.into_boxed_slice(),
        path_ssbo,
        width_ssbo,
        curve_bars: Vec::new(),
        occluders: occluders.into_boxed_slice(),
        common_mask,
        mask,
        curve_horizon: Vec::new(),
        horizon_scratch: Vec::new(),
        mask_tris: Vec::new(),
        curve_fit,
        curve_key,
        own_settings,
        legacy_curves,
        curve_image,
        curve_box: None,
        curve_output: (1, 1),
        aspect_location,
        surface_px_location,
        output_px_location,
        surface_origin: (0, 0),
        reveal_size,
        reveal_map_location,
        ring,
        matte_color_location,
        path_scale_location,
        path_offset_location,
        vao,
        program: shader_program,
        silent_frames: 0,
        background_color,
        config_path: config_filename,
        config_dir,
        bars_from,
        framerate,
        framerate_from,
        bars_follow_shell,
        bars_pool,
        frame_pending: false,
        redraw: false,
        pinned_output,
        on_fullscreen,
        covered,
        hypr_partial: Vec::new(),
        hypr_reply: Vec::new(),
        hypr_busy: false,
        hypr_again: false,
        hypr_query: None,
        poll,
        clock: Clock::new(framerate, Instant::now()),
        compositor_armed: false,
        scene_owed: false,
        audio_paused: false,
        monitor_dark: false,
        link,
        plugin_presence,
        plugin_socket,
        es_sources,
        unanswered: 0,
        stalled: false,
        toplevels: toplevel::Toplevels::default(),
        placed_on: None,
        placed_size: None,
        scale: 1.0,
        sharp: config.general.sharp.unwrap_or(true),
        viewporter: globals.bind(&qh, 1..=1, wayland::ViewData).ok(),
        viewport: None,
        startup_settled: false,
        compositor,
        idle: false,
        qh: qh.clone(),
        conn: conn.clone(),
    };
    // Settle the output list before choosing one. A single roundtrip
    // dispatches the whole initial burst of wl_output events, so retarget()
    // below sees every connected monitor at once and places exactly once. The
    // OutputHandler callbacks it fires do nothing while startup_settled is
    // false
    event_queue
        .roundtrip(&mut simple_window)
        .unwrap_or_else(|e| fatal!("the compositor dropped the connection during setup ({e})"));
    simple_window.startup_settled = true;
    simple_window.retarget(&qh);

    let mut sources = Sources { control: None, hypr: None, held: Vec::new() };
    let watch = |fd: std::os::fd::BorrowedFd<'_>, source| {
        simple_window.poll.add(fd, source).unwrap_or_else(|e| fatal!("cannot watch a descriptor: {e}"));
    };
    match control::bind() {
        Ok(listener) => {
            watch(listener.as_fd(), Source::Control);
            sources.control = Some(listener);
        }
        Err(e) => say!("no control socket: {e}"),
    }
    watch(audio_fd.as_fd(), Source::Audio);
    sources.held.push(audio_fd);
    if let Some(fd) = simple_window.watch.as_ref().and_then(scheme::Watch::event_fd) {
        watch(fd.as_fd(), Source::Watch);
        sources.held.push(fd);
    }
    // Elsewhere, the standard protocol: bound only when the policy is on and
    // Hyprland's IPC is not answering it more precisely
    if on_fullscreen != FullscreenPolicy::Ignore && hypr_events.is_none() {
        match globals.bind::<wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, _, _>(&qh, 1..=3, toplevel::ManagerData) {
            Ok(_) => say!("following fullscreen windows through foreign-toplevel"),
            Err(_) => say!("on_fullscreen is set, but the compositor offers neither Hyprland IPC nor foreign-toplevel; ignoring fullscreen windows"),
        }
    }
    if let Some(link) = &simple_window.link {
        watch(link.fd(), Source::Plugin);
    }
    if let Some(events) = hypr_events {
        watch(events.as_fd(), Source::Hypr);
        sources.hypr = Some(events);
    }
    // The signal handler writes here, so SIGTERM wakes a loop that is asleep
    // SAFETY: eventfd returns a fresh descriptor or -1, checked below
    let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if wake >= 0 {
        WAKE.store(wake, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: just created, and owned by nothing else
        let wake = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(wake) };
        watch(wake.as_fd(), Source::Wake);
        sources.held.push(wake);
    }
    simple_window
        .poll
        .add_once(conn.backend().poll_fd(), Source::Wayland)
        .unwrap_or_else(|e| fatal!("cannot watch the compositor connection: {e}"));
    simple_window.compositor_armed = true;
    // Startup is done: config text, shader sources, the curve's dense
    // samples and the driver's setup scratch are freed, and this returns the
    // pages to the kernel instead of keeping them for a run that never
    // allocates again
    // SAFETY: malloc_trim only walks glibc's own free lists
    unsafe { libc::malloc_trim(0) };
    simple_window.run(event_queue, sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> impl Iterator<Item = std::ffi::OsString> {
        words.iter().map(std::ffi::OsString::from).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn an_empty_config_path_is_refused_by_name() {
        assert_eq!(config_arg(args(&[])), Ok(None), "the default config");
        assert_eq!(config_arg(args(&["--config", "/c.toml"])), Ok(Some(PathBuf::from("/c.toml"))));
        assert_eq!(config_arg(args(&["--config", ""])), Err("--config was given an empty path"));
        assert_eq!(config_arg(args(&["--config"])), Err("--config takes one path"));
        assert_eq!(config_arg(args(&["--config", "a", "b"])), Err("--config takes one path"));
    }
}
