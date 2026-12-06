//! Startup: config resolution through to the running event loop.

use super::*;

fn default_config_path() -> PathBuf {
    let dir = config::config_dir();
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
fn migrate_curves(dir: &std::path::Path, config: &config::Config) {
    #[derive(serde::Serialize)]
    struct Migrated<'a> {
        mode: &'static str,
        curve: &'a config::CurveConfig,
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
        config::round_floats(&mut value);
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
    // glibc raises its mmap threshold after each large free, after which big
    // buffers come from the heap and stay resident once freed: a scene for
    // the plugin and an occluder mask are megabytes, made now and then
    // SAFETY: only changes allocator parameters, before any thread exists
    unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10) };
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
    // goes away, but Hyprland does not reliably repaint underneath it
    unsafe {
        libc::signal(libc::SIGTERM, on_terminate as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_terminate as *const () as libc::sighandler_t);
    }

    // A typo in a hand-edited file is the likeliest failure here: said with
    // the file, line and column toml reports, then exit 1, never a panic
    let config_str = fs::read_to_string(&config_filename).unwrap_or_else(|e| fatal!("cannot read {}: {e}", config_filename.display()));
    let config: Config = toml::from_str(&config_str).unwrap_or_else(|e| fatal!("{}: {e}", config_filename.display()));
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
    // The plugin went away from the last image, saying why when it did: this
    // one draws on its surfaces until the plugin loads again
    let plugin_left = env::var("CAVAWALL_PLUGIN_LEFT").ok();
    // SAFETY: no thread exists yet
    unsafe {
        env::remove_var("CAVAWALL_REEXEC");
        env::remove_var("CAVAWALL_WARM");
        env::remove_var("CAVAWALL_LOCK_FD");
        env::remove_var("CAVAWALL_PLUGIN_LEFT");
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
    for (key, colour) in config
        .colors
        .iter()
        .map(|(k, c)| (format!("colors.{k}"), c))
        .chain(std::iter::once(("general.background_color".to_owned(), &config.general.background_color)))
    {
        if config::try_color_from_hex(colour.hex(), 1.0).is_none() {
            fatal!("{}: {key} = {:?} is not a colour; write it as \"#rrggbb\"", config_filename.display(), colour.hex());
        }
    }
    // A bare file name's parent is "", which nothing can watch
    let config_dir = config_filename
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
    migrate_curves(&config_dir, &config);
    let legacy_curves: HashSet<String> = config.curves.iter().flat_map(|m| m.keys().cloned()).collect();
    // CAVAWALL_OUTPUT wins over the config file: `cavawall move` relaunches
    // with it set, so argv stays exactly [binary] for everything that finds
    // this process by its command line. It pins one monitor, every monitor
    // or not
    let pin = env::var("CAVAWALL_OUTPUT").ok().filter(|s| !s.is_empty());
    let placement = match config.general.outputs.unwrap_or_default() {
        Outputs::All if pin.is_none() => Placement::All {
            skip: config.general.skip_outputs.clone().unwrap_or_default(),
            own_looks: config.general.output_settings.unwrap_or_default() == OutputSettings::Wallpaper,
        },
        _ => Placement::One,
    };
    let pinned_output = pin.or_else(|| config.general.preferred_output.clone().filter(|_| matches!(placement, Placement::One)));

    // One look for the wallpaper, or in own-look mode one per wallpaper any
    // monitor shows: the sources that name a monitor list every one
    let resolve = |wallpaper: Option<&look::Wallpaper>| look::Look::resolve(&config, &config_dir, &config_filename, wallpaper, &legacy_curves);
    let (mut looks, mut off_keys, mut shown_keys) = (Vec::new(), HashSet::new(), Vec::new());
    let wallpaper_key;
    if let Placement::All { own_looks: true, .. } = placement {
        let shown = cavawall::wallpaper::shown();
        let mut described: Vec<(PathBuf, Option<look::Wallpaper>)> = Vec::new();
        for path in shown.fallback.iter().chain(shown.named.iter().map(|(_, p)| p)) {
            if !described.iter().any(|(p, _)| p == path) {
                described.push((path.clone(), wallpaper::describe(path)));
            }
        }
        let key_of = |path: &std::path::Path| described.iter().find(|(p, _)| p == path).and_then(|(_, w)| w.as_ref().map(|(k, _)| k.clone()));
        shown_keys = shown.named.iter().map(|(n, p)| (n.clone(), key_of(p))).collect();
        let mut seen: Vec<Option<String>> = Vec::new();
        for (_, wallpaper) in &described {
            let key = wallpaper.as_ref().map(|(k, _)| k.clone());
            if seen.contains(&key) {
                continue;
            }
            seen.push(key.clone());
            match resolve(wallpaper.as_ref()) {
                Some(l) => looks.push(l),
                None => {
                    off_keys.extend(key);
                }
            }
        }
        // No wallpaper the source can name: config.toml's defaults
        if described.is_empty() {
            looks.extend(resolve(None));
        }
        wallpaper_key = shown.fallback.as_deref().and_then(key_of);
        if looks.is_empty() {
            dormant::run(config_filename, config_dir, wallpaper_key, pinned_output);
        }
    } else {
        // Read unconditionally: a per-wallpaper file may choose the figure
        let wallpaper = wallpaper::current().and_then(|w| wallpaper::describe(&w));
        wallpaper_key = wallpaper.as_ref().map(|(key, _)| key.clone());
        match resolve(wallpaper.as_ref()) {
            Some(l) => looks.push(l),
            // Off on this wallpaper: cava, GL and the surface are not wanted
            None => dormant::run(config_filename, config_dir, wallpaper_key, pinned_output),
        }
    }

    // One row of the analysis per bar count, all at the highest rate any look
    // asks for: cava's rate is how many samples a frame takes, which they share
    let framerate = looks.iter().map(|l| l.framerate).max().unwrap_or(config.general.framerate);
    let mut counts: Vec<u32> = Vec::new();
    for l in &mut looks {
        l.row = counts.iter().position(|n| *n == l.cava_bars).unwrap_or_else(|| {
            counts.push(l.cava_bars);
            counts.len() - 1
        });
    }
    let counts: Vec<usize> = counts.iter().map(|n| *n as usize).collect();
    let audio = crate::audio::Audio::new(crate::audio::settings(&config, framerate), &counts, config.general.audio_source.as_deref()).unwrap_or_else(|e| fatal!("{e}"));
    // The one failure a person meets by running this outside a Wayland
    // session: a message, not a panic
    let conn = Connection::connect_to_env().unwrap_or_else(|e| fatal!("cannot reach a Wayland compositor ({e}); is WAYLAND_DISPLAY set?"));
    let (globals, mut event_queue, compositor, layer_shell) = bind_shell(&conn);
    let qh = event_queue.handle();
    let poll = Poll::new().unwrap_or_else(|e| fatal!("cannot start the event loop: {e}"));

    // On Hyprland with the plugin loaded, it draws, and this process loads no
    // GPU driver at all. If it goes, the next image draws on the surfaces
    let plugin_socket = plugin::socket_path();
    let plugin_off = if config.general.plugin == Some(false) {
        Some("[general] plugin = false")
    } else if env::var_os("CAVAWALL_PLUGIN").is_some_and(|v| v == "0") {
        Some("CAVAWALL_PLUGIN=0")
    } else {
        None
    };
    let (spare_link, plugin_presence) = match (plugin_off, &plugin_socket, plugin_left) {
        (Some(why), _, _) => (None, plugin::Presence::Off(why)),
        (None, None, _) => (None, plugin::Presence::Elsewhere),
        (None, Some(_), Some(why)) if why.is_empty() => (None, plugin::Presence::Closed),
        (None, Some(_), Some(why)) => (None, plugin::Presence::Declined(why)),
        (None, Some(socket), None) => plugin::open(socket),
    };
    if let plugin::Presence::Refused(e) = &plugin_presence {
        say!("the Hyprland plugin will not answer ({e}); drawing on the surface");
    }
    let through_plugin = spare_link.is_some();
    if through_plugin {
        say!("drawing through the Hyprland plugin");
        for l in &mut looks {
            l.plugin_sources();
        }
    }
    // Premultiplied, as the compositor reads the surface
    let background_color = {
        let [r, g, b, a] = array_from_config_color(&config.general.background_color);
        [r * a, g * a, b * a, a]
    };
    let gpu = (!through_plugin).then(|| {
        let gpu = gpu::Gpu::new(&conn, (&compositor, &layer_shell), &qh, background_color);
        let compiling = heap_in_use();
        // SAFETY: the context is current on the bootstrap surface
        unsafe {
            for l in &mut looks {
                l.build_gl();
            }
            warm_up(&gpu, &looks);
        }
        let mut compiler_kept = heap_in_use().saturating_sub(compiling);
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
            let _ = egl.make_current(gpu.display, None, None, None);
            let _ = egl.terminate(gpu.display);
            fatal!("cannot start again: {}", process::exec_self(process::Pin::Keep, &[("CAVAWALL_WARM", "1")]));
        }
        gpu
    });

    // One watch over the palette, the shell, the wallpaper and the plugin's
    // socket. The wallpaper is watched whenever any wallpaper has settings of
    // its own, or each monitor follows its own: moving onto or off one of
    // them can change everything
    let watch = scheme::Watch::new(
        looks.iter().any(|l| l.follow_colors),
        looks.iter().any(|l| l.bars_follow_shell),
        !legacy_curves.is_empty() || any_wallpaper_settings(&config_dir) || matches!(placement, Placement::All { own_looks: true, .. }),
        plugin_socket.as_deref().filter(|_| plugin_off.is_none()),
    );
    // Opt-in: with the policy at ignore, Hyprland's socket is never opened.
    // The first reading comes before the first placement, so an instance
    // started under a game does not flash onto its monitor first
    let on_fullscreen = config.general.on_fullscreen.unwrap_or_default();
    let hypr_events = (on_fullscreen != FullscreenPolicy::Ignore).then(hypr::events).flatten();
    let covered = hypr_events.as_ref().and_then(|_| hypr::covered()).unwrap_or_default();

    let audio_fd = audio.fd().unwrap_or_else(|e| fatal!("cannot watch the audio source ({e})"));
    let mut state = AppState {
        idle: false,
        audio_paused: false,
        stalled: false,
        compositor_armed: false,
        silent_frames: 0,
        clock: Clock::new(framerate, Instant::now()),
        framerate,
        looks,
        views: Vec::new(),
        next_view: 0,
        gpu,
        through_plugin,
        plugin_presence,
        plugin_socket,
        spare_link,
        placement,
        shown_keys,
        off_keys,
        wallpaper_key,
        qh: qh.clone(),
        poll,
        audio,
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        layer_shell,
        compositor,
        viewporter: globals.bind(&qh, 1..=1, wayland::ViewData).ok(),
        // The plugin says when its monitors go dark itself
        power_manager: if through_plugin { None } else { globals.bind(&qh, 1..=1, wayland::PowerManagerData).ok() },
        conn: conn.clone(),
        watch,
        config_path: config_filename,
        config_dir,
        legacy_curves,
        background_color,
        pinned_output,
        on_fullscreen,
        covered,
        hypr_partial: Vec::new(),
        hypr_reply: Vec::new(),
        hypr_busy: false,
        hypr_again: false,
        hypr_query: None,
        toplevels: toplevel::Toplevels::default(),
        sharp: config.general.sharp.unwrap_or(true),
        startup_settled: false,
    };
    // Settle the output list before choosing: one roundtrip dispatches the
    // whole initial burst of wl_output events, so retarget() sees every
    // connected monitor at once and places exactly once
    event_queue.roundtrip(&mut state).unwrap_or_else(|e| fatal!("the compositor dropped the connection during setup ({e})"));
    state.startup_settled = true;
    state.retarget(&qh);

    let mut sources = Sources { control: None, hypr: None, held: Vec::new() };
    let watch = |fd: std::os::fd::BorrowedFd<'_>, source| {
        state.poll.add(fd, source).unwrap_or_else(|e| fatal!("cannot watch a descriptor: {e}"));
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
    if let Some(fd) = state.watch.as_ref().and_then(scheme::Watch::event_fd) {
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
    state.poll.add_once(conn.backend().poll_fd(), Source::Wayland).unwrap_or_else(|e| fatal!("cannot watch the compositor connection: {e}"));
    state.compositor_armed = true;
    // Startup is done: config text, shader sources and the driver's setup
    // scratch are freed, and this returns the pages to the kernel instead of
    // keeping them for a run that never allocates again
    // SAFETY: malloc_trim only walks glibc's own free lists
    unsafe { libc::malloc_trim(0) };
    state.run(event_queue, sources)
}

/// The driver compiles once more at the first draw, for the state the
/// program draws under. One instance of each look into a pixel of the
/// surfaces' own format, never presented, has that happen here
///
/// # Safety
/// The context is current and every look's GL is built
unsafe fn warm_up(gpu: &gpu::Gpu, looks: &[look::Look]) {
    let (mut vao, mut heights, mut storage, mut mask, mut fbo, mut pixel) = (0, 0, [0u32; 3], 0, 0, 0);
    // SAFETY: the caller guarantees the context; every name is made here and
    // deleted before returning
    unsafe {
        // The context may be on no surface: an RGBA8 pixel stands in for one
        gl::GenFramebuffers(1, &raw mut fbo);
        gl::GenRenderbuffers(1, &raw mut pixel);
        gl::BindRenderbuffer(gl::RENDERBUFFER, pixel);
        gl::RenderbufferStorage(gl::RENDERBUFFER, gl::RGBA8, 1, 1);
        gl::BindFramebuffer(gl::FRAMEBUFFER, fbo);
        gl::FramebufferRenderbuffer(gl::FRAMEBUFFER, gl::COLOR_ATTACHMENT0, gl::RENDERBUFFER, pixel);
        gl::Viewport(0, 0, 1, 1);
        gl::GenVertexArrays(1, &raw mut vao);
        gl::BindVertexArray(vao);
        gl::BindBuffer(gl::ARRAY_BUFFER, gpu.quad_vbo);
        gl::VertexAttribPointer(0, 2, gl::FLOAT, gl::FALSE, 8, std::ptr::null());
        gl::EnableVertexAttribArray(0);
        gl::GenBuffers(1, &raw mut heights);
        gl::BindBuffer(gl::ARRAY_BUFFER, heights);
        gl::BufferData(gl::ARRAY_BUFFER, 2, [0u8; 2].as_ptr().cast(), gl::STATIC_DRAW);
        gl::VertexAttribPointer(1, 1, gl::UNSIGNED_SHORT, gl::TRUE, 2, std::ptr::null());
        gl::EnableVertexAttribArray(1);
        gl::VertexAttribDivisor(1, 1);
        // One bar of nothing and one texel of nothing for a curve to read
        gl::GenBuffers(3, storage.as_mut_ptr());
        for (buffer, binding) in storage.iter().zip([1, 3, 4]) {
            look::upload_storage(*buffer, binding, &[0u8; 16]);
        }
        gl::GenTextures(1, &raw mut mask);
        gl::BindTexture(gl::TEXTURE_2D, mask);
        gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as i32);
        gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as i32);
        view::upload_mask(mask, &curve::Mask::Narrow(vec![0]), (1, 1));
        for l in looks {
            l.bind();
            gl::DrawArraysInstancedBaseInstance(gl::TRIANGLE_STRIP, 0, 4, 1, 0);
        }
        gl::Finish();
        gl::BindFramebuffer(gl::FRAMEBUFFER, 0);
        gl::DeleteFramebuffers(1, &raw const fbo);
        gl::DeleteRenderbuffers(1, &raw const pixel);
        gl::DeleteVertexArrays(1, &raw const vao);
        gl::DeleteBuffers(1, &raw const heights);
        gl::DeleteBuffers(3, storage.as_ptr());
        gl::DeleteTextures(1, &raw const mask);
    }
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
