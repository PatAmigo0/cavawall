# For Claude (or any agent working in this repo)

A Wayland layer-shell visualiser that draws cava's bars over the wallpaper,
with cava's analysis ported in (`src/cava.rs`). Long-lived
background process: it runs for a whole session at the configured framerate, so
per-frame cost matters and startup cost does not.

## Comments

- **Short. Crucial info only.** Say the point once and stop. A comment that
  restates the code is noise; one that says *why* a line is the way it is, or
  what breaks without it, earns its place.
- **A single `-`, never `--`.** In comments, doc comments, printed output and
  prose files alike. Flags like `--config` are untouched.
- Prefer recording a measurement over an adjective: "8 frames (0.18s)" beats
  "quickly".
- **State what IS, never what WAS.** No history in comments: not what upstream
  did, not what the old form allocated, not "used to be". Git holds that.
- No narration, no asides, no justification of a choice against alternatives
  nobody proposed. If a constraint is real, name the constraint.
- Commit messages are where reasoning and history belong.
- **Abstract, not branded.** A comment names the mechanism, not the product.
  Identifiers, paths and file names in code are exempt.
- **No full stop at the end of a comment.** Interior sentences keep theirs.

## Build and install

```bash
cargo build --release
cargo install --path . --force --root "$HOME/.local"
```

`.cargo/config.toml` asks for `target-cpu=native`: cavawall runs on the machine
that built it. A packager overrides it with `RUSTFLAGS` in the environment,
which wins over the file - the PKGBUILD does exactly that. On the author's
machines the real build is `rust-pgo build cavawall` (PGO + BOLT).

## Testing against a live compositor

**Never start a test instance by hand. Use `scripts/test-instance.sh`.**

```bash
scripts/test-instance.sh my-test.toml bash -c '$CTL status; touch $SILENT; sleep 2; $CTL status'
TEST_ENV=CAVAWALL_DEBUG=1 TEST_LOG=1 scripts/test-instance.sh my-test.toml sleep 5
```

It gives the instance its own runtime dir - its own lock and control socket,
so the session's cavawall is never touched - and its sound from
`scripts/fake-audio` through a pipe (`CAVAWALL_PCM`), so nothing has to play
and the real analysis makes the frames, loud and moving on demand
(`touch $SILENT` makes them silent, to test parking). `TEST_AUDIO=live` runs
it on live PipeWire instead. The command runs with `PID`, `CTL`
(cavawall aimed at the test socket) and `SILENT` set. **The Hyprland plugin
stays off (`CAVAWALL_PLUGIN=0`) unless `TEST_PLUGIN=1`**: it serves one
cavawall, and a test instance would take it from the session's.

The EXIT/INT/TERM trap stops the instance, the fake audio and the command, and
removes the runtime dir, however the command ends. **This matters because a
forgotten instance is bars drawn on someone's screen** - it happened, from a
measurement whose last step failed before its manual stop. Anything else you
spawn in a test (a tuner, a browser) needs the same treatment: a trap, and a
check afterwards that nothing is left:

```bash
pgrep -af 'release/cavawal[l]|fake-audi[o]|cavawall-tun[e]'   # must be empty
```

Bracket one letter of every `pgrep -f`/`pkill -f` pattern: an unbracketed one
matches the shell running it and kills your own command.

## Running it

The session's instance runs as `cavawall.service` (`packaging/`, written per
binary by `cavawall service install`) where the session activates
`graphical-session.target`; `cavawall start`/`restart` go through it then, and
start the binary directly anywhere else. The dotfiles' `cavawall-launch` is a
thin wrapper over the same.

**argv must stay exactly `[binary]`.** The launcher and `cavawall-theme.fish`
identify this process by an exact argv match. New knobs go
in `config.toml` or an env var (`CAVAWALL_OUTPUT`, `CAVAWALL_DEBUG`), never a
CLI flag. `--config` exists for tests only. Any other first word is a command:
`cli_help::dispatch` execs cavawallctl with it (and `CAVAWALL_AS=cavawall`, so
help and completions say `cavawall`), which is why `cavawall tune` and
`cavawall status` never reach the daemon. The helpers install to
`lib/cavawall/` beside `bin/`, off PATH; `cavawall::helper` finds them there,
then beside the binary (`target/release`), then on PATH.

**Stop with SIGTERM or `cavawall stop`, never SIGKILL.** The exit path
paints one transparent frame and round-trips; a hard kill leaves the last bars
burnt onto the wallpaper.

## Messages and failures

**Print with `say!`, fail with `fatal!`; never `eprintln!`, never a panic on a
path a user can reach.** The session's instance runs with no terminal, so
`say!` writes the line to stderr and to `~/.local/state/cavawall/cavawall.log`;
`fatal!` also records it in `last-exit` and exits 1. A panic hook and a
fatal-signal handler record the rest (`log.rs`), and every clean stop names
its reason through `clear_and_exit`. A failure worth a message says what to
do about it. `expect` stays only where the invariant is the program's own
(a piped stdin exists), not the system's.

## The loop

**One epoll set and one `epoll_wait` per wakeup** (`src/events.rs`). There is
no event-loop library and no timer descriptor, and nothing is re-armed on the
way in or out. The sources are the audio (PipeWire's loop fd, or the test
pipe), the inotify watch, the control socket, Hyprland's sockets, an eventfd
the signal handler writes, and the Wayland connection. The only timeout is
the frame clock's deadline.

- **Frames keep the configured rate exactly.** `events::Clock` schedules
  each a period after the last was due. A buffer landing within a quarter
  period of a due frame makes it on that wakeup; the rest come on the timer.
  Each frame takes what `cava::Engine::take` says of the queue, as cava's
  main loop does. Asleep (`general.sleep_timer`) there is no timer at all:
  capture from a sink's monitor runs only while `capture::Playback` sees a
  playback stream running or a link into a sink from anything else (a JACK
  client, a source linked straight in), silence is dropped as it arrives,
  and the first sound makes a frame on the spot. Only links that could sound
  in a sink are bound: a monitor reader's link starts and stops with every
  reading, and each change would be a wakeup.
- **The compositor's events are read with each frame** (`events::sync`), not
  as they arrive. A commit draws several replies within a millisecond, and
  each would be a wakeup. The socket wakes the loop only while
  `wants_compositor()` holds, which is when no frames are coming or a made
  frame waits on its callback.
- **An output that shows nothing pauses capture.** Two seconds of frames
  with the last drawn one's callback still out (the output off, the session
  locked) stop capture and the analysis (`stall()`); the callback, when it
  comes, starts them again. Drawing waits on that callback anyway.
- **The read guard goes first.** After a wait, the prepared read is made or
  dropped before anything else touches the connection. A swap waits for every
  reader, and this one would never come back.
- **A frame is drawn when both halves are in**: a frame callback has arrived
  (`redraw`) and the analysis has made a frame since the last draw (`fresh`).
  Whichever arrives second calls `draw()`, through `maybe_draw()`.
- **Never draw inside Wayland dispatch.** A swap reads the Wayland socket and
  queues the next callback, so drawing in the frame handler kept dispatch
  busy for as long as audio played and starved every other source - the
  control socket went unanswered (measured: 4s timeouts). The frame handler
  and configure only set flags.
- **Parking** is decided per frame in `frames_arrived()`, against the one
  threshold in `is_silent()`: after 23 silent frames nothing is drawn or
  committed, and a loud frame unparks.
- **One callback in flight.** `frame_pending` guards it; `place_on` resets it,
  since a new surface carries none.

## Hot path

- **No allocation.** `cava_buffer` and `prev_frame` are `Box<[u8]>` sized
  once from the bar count; the analysis and the capture queue allocate only
  at startup.
- **The analysis is cava's.** `scripts/cava-reference.c` builds what cava
  itself makes of a test signal. `frames_match_cavas` holds the `precise`
  path (`Fft`: f64, the bass FFT on every frame) to it bit for bit, and
  `single_precision_stays_close_to_cava` holds the default (`FastFft`: f32,
  half-size complex FFTs unpacked per bar, the bass one on decimated input)
  to 1/2000 of a bar's height. The exact path keeps cava's unfused
  arithmetic; the default fuses with `fma`. A change to `src/cava.rs` keeps
  both passing; its cost is `cargo run --release --example cost`, and
  `-- 0 cold` times frames that start from cold caches, as the visualiser's
  do.
- **The swap is most of a frame.** On i915 the submission inside
  `eglSwapBuffers` costs 150-190 µs of kernel time a frame, against 12-25 µs
  for the analysis: a frame not drawn is the saving that counts.
- **Per frame: a 46-byte memcpy into the persistent height ring, one clear,
  one instanced draw, one swap.** The ring is `glBufferStorage` + a coherent
  persistent map (GL 4.4); the base instance picks the slot. A frame that
  moves no bar a whole pixel is skipped entirely - no commit. The pixel is
  the longest bar's (`curve_extent`, `circle_extent`), not the surface's.
- **GL state is set once** - program, VAO, blend, textures on units 0 and 1.
  Only `MaskPass::rasterise` binds anything else, and it hands the bar program
  and VAO back.
- **Every mode is one draw call.** Curve occluders are rasterised once per
  configure into an R16UI mask (a bit per occluder, XOR parity fill), and the
  curve fragment stage discards against each bar's mask. There is no stencil
  buffer in the EGL config at all.
- **Optional features are compile-time variants.** `radius` and `reveal` are
  `#define`d into the shaders at startup only when used, so a config without
  them runs exactly the shaders it always did. The finishes are the same:
  `MATTE`, `OPACITY`, the circle and curve `RAMP` and the curve's `OCCLUDE`
  test exist only when they would change a pixel, and `PATH_PALETTES` only
  when a curve path has a palette of its own. Every define combination must
  compile and link: run `scripts/check-shaders.py` after touching a shader.

## Things that look wrong but are not

- A start can exec itself once before anything is shown. A GPU driver that
  has just compiled the shaders keeps its compiler in memory for good (46 MB
  of heap and 14 MB mapped on NVIDIA), and a fresh image loads them from the
  driver's cache instead. `CAVAWALL_WARM` makes it once only.
- The never-presented draw at startup is what makes that work: NVIDIA
  compiles again at a program's first draw, for the state it draws under,
  and the mask program gets one too.
- `glReleaseShaderCompiler` follows that draw: Mesa frees its GLSL built-ins
  there, 5.7 MB of heap. Nothing compiles later; a shader that did would
  still build, with the built-ins loaded again.
- `exec_self` marks every descriptor close-on-exec first. The GPU driver
  opens a render node without O_CLOEXEC, so each re-exec carried one more.
- A wallpaper with `disabled = true` runs `dormant::run`: no capture, no EGL,
  only the control socket, the wallpaper watch and a Wayland connection,
  held so it ends with the compositor as the full instance does.

- `surface.frame()` goes **before** the swap: the request is double-buffered
  state and needs a commit after it, which the swap provides.
- The park path deliberately does **not** commit. Hyprland damages a layer by
  its geometry on any commit, buffer attached or not.
- The bar count is **startup-only**: it sizes the analysis and the instance
  buffers. Changing it re-execs (`reexec()`).
- The swap interval is set on **every** new EGL surface (`rebind_egl`): it
  belongs to the surface, and a new one is back at 1, which on NVIDIA means
  FIFO - a second commit per frame and a vsync wait inside every swap.
- `place_on` keeps the old `LayerSurface` alive until EGL has moved: dropping
  one destroys its `wl_surface` too, and the EGL window still points there.
- Configure only resizes the `wl_egl_window` and marks a redraw. Hyprland
  sends a new surface two configures back to back, and drawing on the first
  commits a frame at a size the second makes stale.
- The fragment shader indexes `gradient_colors_size - 2` with no lower bound.
  That is safe only because `gradient_buffer()` uploads a lone configured stop
  twice; do not "optimise" that duplication away.

## Pixels and scale

**After `place_on`, every size is the surface's own pixels**: `width`,
`height`, `surface_origin`, `curve_output`, `curve_box` and the uniforms
built from them. Sharp on a scaled monitor, those are the monitor's pixels.
Only what the compositor is told stays logical: the layer-shell size and
margins, the viewport destination and the plugin's region (`logical()`).
Placement is computed in logical pixels and converted once at the end of
`place_on` (`px()`), so a margin lands where Hyprland puts it.

## The Hyprland plugin

**`hyprland/` draws the bars inside Hyprland's frame when it is loaded, and
cavawall then presents nothing** (`src/plugin.rs`, `hyprland/README.md`).
Every shader must compile as GLSL ES 3.20 too: `plugin::es_source` swaps
the version, wraps a vertex `main` to flip Y and maps `SURFACE_PX` (never
read `gl_FragCoord` directly). After touching a shader or the scene, test
in a nested Hyprland, never the session's: `Hyprland -c <empty file>` opens
one in a window (0.57 reads configs as Lua), `hyprctl -i <sig> plugin load`
loads the plugin there, and a test instance run with that instance's
`WAYLAND_DISPLAY` and `HYPRLAND_INSTANCE_SIGNATURE` and `TEST_PLUGIN=1`
draws through it, switching over when the plugin loads. Kill
the nested compositor by its own PID, never by name.

- **The plugin runs inside the compositor**: every event source and
  signal listener it adds, the idle one for a deferred refusal and the
  monitor's `dpmsChanged` included, is removed on disconnect (a member of
  `SClient`, which disconnect resets), or an unload leaves Hyprland calling
  into unmapped code. GL state it
  touches goes back through `SSavedState`, and `make -C hyprland lint` must
  be silent.
- **A setup is checked before any of it is used**, as a local, and a
  refusal reaches cavawall as `MSG_REFUSED`: Hyprland's own log is off by
  default.
- **Monitors come and go, turn, and go dark**: `hyprctl -i <sig> output
  create headless` and `output remove <name>` test hotplug nested; a Lua
  rule with `transform = 1` tests a rotated monitor, which the plugin
  refuses; `hyprctl -i <sig> dispatch 'hl.dsp.dpms("off")'` darkens one,
  which pauses capture until it is on again.

## The surface's alpha

**Compositors read the surface as premultiplied**: colour blends with
`SRC_ALPHA, ONE_MINUS_SRC_ALPHA` and alpha with `ONE, ONE_MINUS_SRC_ALPHA`
(`BlendFuncSeparate`), and the clear colour is premultiplied. One
`BlendFunc` for both squares the alpha and lets the wallpaper through too
far. A white bar at 0.5 over grey 128, read off a nested screenshot, must
come out about 191, not 223.

## Before calling it done

```bash
cargo clippy --release --all-targets   # must be silent
cargo test --release
node scripts/check-tune.mjs            # after touching tune.html
make -C hyprland lint                  # after touching the plugin; must be silent
```

Tests cover what the GPU cannot: placement maths, damage rects, the occluder
resolution and triangulation, the QOI decoder, the reveal map. Changes to the
GL or placement paths still need a real run through `scripts/test-instance.sh`
and a `grim` of the result.

`check-tune.mjs` parses the whole page script and runs its `curves and edges`
section, which holds no page state for this reason, on drawn pictures with
known answers. A curve change goes into both `curve.rs` and that section.
**The page is compiled into `cavawall-tune`** (`include_str!`): rebuild it
after editing `tune.html`, or a headless run tests the old page.
