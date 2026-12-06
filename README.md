<h1 align="center">cavawall</h1>

<p align="center">A Wayland audio visualiser that draws <a href="https://github.com/karlstav/cava">cava</a>'s bars onto your wallpaper, behind your windows.</p>

<p align="center">
  <img src="media/hero.gif" width="100%" alt="Bars standing along a mountain ridge, hidden behind the peak">
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-2024-orange.svg" alt="Rust">
  <img src="https://img.shields.io/badge/Wayland-layer--shell-green.svg" alt="Wayland">
  <img src="https://img.shields.io/badge/OpenGL-4.3%2B-blue.svg" alt="OpenGL">
  <img src="https://img.shields.io/badge/license-GPL--3.0-lightgrey.svg" alt="GPL-3.0">
</p>

A fork of [rs-pro0/wallpaper-cava](https://github.com/rs-pro0/wallpaper-cava)
## Features

### Bars that belong to the picture

Three figures: a **row**, a **circle**, and a **curve** - bars standing along a
path you draw over the wallpaper, following a ridge or a skyline, and hiding
behind whatever you mark as in front of them. Everything is placed on the
image, not the screen, so a figure lands on the same ridge on any monitor.

Each wallpaper keeps its own settings, keyed by the image's content: rename or
move the file and they follow it. That includes its own palette, one more for
any path of a curve, or no bars at all: a wallpaper can turn cavawall off.

### Styles

<p align="center">
  <img src="media/styles.gif" width="100%" alt="Rounded, segmented bars with the palette running along the row">
</p>

Rounded tips, LED-style blocks, colours up each bar or along the row and
mirrored bars that reach both ways from their line

<p align="center">
  <img src="media/bars.gif" width="100%" alt="A thin mirrored row on the horizon of a sunset over water">
</p>

<p align="center">
  <img src="media/circle.gif" width="100%" alt="A segmented ring of bars around a black hole">
</p>

### X-ray

<p align="center">
  <img src="media/xray.gif" width="100%" alt="Bars over a city that show a different, hidden picture through them">
</p>

The bars become windows onto a hidden picture: the wallpaper itself through a
filter (inverted, desaturated, hue-shifted, blurred), or any picture you pick.
It lines up pixel for pixel with the wallpaper underneath, and can follow the
beat - quiet bars keep their colour, loud ones show the picture.

### The editor

<p align="center">
  <img src="media/tune.png" width="100%" alt="cavawall tune: the wallpaper with a curve being edited, layers on the left, settings on the right">
</p>

`cavawall tune` opens an editor in your browser: the current wallpaper, with a
live preview in the real gradient over the part your monitor shows. Save
applies everything to the running visualiser in place. A video wallpaper
shows as one of its frames, with ffmpeg installed.

- **Shape**: drag the row, the circle or a curve's points on the image; bar
  count, height, placement, anchors
- **Curves**: a click adds a point after the last one, before the first while
  that one is selected, or into the line where it lands, so a path can turn
  back on itself. The selected point's handles set how sharply the path
  turns there, down to a corner. **Snap to edge** pulls a rough line onto the
  picture's edge, and the **magnetic** tool traces one between clicks
- **Look**: rounded tips, blocks, mirror, colours along the row, opacity and
  matte; the x-ray with its picture and filters; the palette, stop by stop,
  for every wallpaper or only this one
- **Audio**: input source, sensitivity, frame rate, smoothing; which monitor
  and what a fullscreen window does; where the wallpaper and palette come
  from; notifications
- A **layers card** for a curve's paths and occluders, with a grid of which
  occluder hides which path; it folds away. A path can have its own count
  and palette, and **Every path** edits them all at once. The **point
  editor** opens next to the selected point. The settings panel can be
  **dragged anywhere**
- **Off on this wallpaper**, for one that is better left bare
- Undo, redo, and a warning for unsaved changes. Settings shared by every
  wallpaper are written into `config.toml` with its comments kept

### Live Colours

The gradient can follow a live palette and changes in place, with no restart:
Caelestia's, pywal's, or any JSON file a theme tool writes. The wallpaper is
followed the same way - from Caelestia, swww, waypaper, a file, or a command
of your own - so each wallpaper gets its own figure whatever sets it.

### Capabilities

- **Every monitor from one process** (`outputs = "all"`): one capture, an
  analysis per bar count and a surface per monitor, each with its own
  wallpaper's settings or all the same; `skip_outputs` leaves one out
- **Steps aside for fullscreen windows** (`on_fullscreen`): moves to a free
  monitor, or unmaps and stops capture until one is free; on every monitor,
  only the covered one hides. Hyprland through its IPC; Sway, river, niri,
  labwc and Wayfire through foreign-toplevel. Off by default, and off costs
  nothing
- **Notifications** for errors and crashes - optionally starts and stops -
  through your notification daemon, Hyprland, or a command
- **A log and a reason for every exit**: `cavawall log` shows what happened
  and `cavawall log last-exit` why it last stopped, a crash included. Every
  failure a user can meet says what to do about it

### Performance

cavawall is a **super performant** audio visualiser. It runs all day, so it
is built to cost nothing when it can:

- **One draw call per frame**, whatever the figure: a curve with several paths
  and occluders included. Occluders are rasterised once, when the surface is
  placed, into a bitmask the bars test.
- **cava's analysis runs inside it**, ported: no cava process, no pipe, no
  `write` per bar. A frame of 46 mono bars takes 9 µs on a performance core
  of an Intel Core Ultra 5 125U and 19 µs on an efficiency core, under a
  quarter of cava's own arithmetic. The bass FFT reads the input filtered and
  kept at an eighth of the rate. The FFTs run in f32 at half size on packed
  frames, and each bar unpacks only the bins it sums, so most of the
  spectrum is never stored. The channels take turns in one set of buffers,
  the rings are planar, the smoothing has no branches, monstercat and waves
  are a pass each way rather than a loop over every pair of bars, and
  silence skips the FFTs. A bar lands within 1/2000 of its height of
  cava's.
- **Few wakeups per frame.** A frame due when an audio buffer lands is made
  on that wakeup, and the compositor's replies are read with the next frame
  instead of as they arrive.
- **Two bytes per bar per frame** reach the GPU, copied into a persistently
  mapped buffer. A frame identical to the last is not drawn.
- **Styles you do not use are not compiled in.** Each is a shader variant, so
  plain bars run plain shaders.
- **Silence parks it.** After half a second of silence nothing is drawn or
  committed; with `sleep_timer` the analysis stops too, and capture stops
  until PipeWire reports a stream playing. The first sound wakes it at once.
- **Off is off.** On a wallpaper with cavawall turned off there is no surface,
  no capture and no GL context, only a process waiting for the next wallpaper.
- **The shader compiler is not kept.** A start that had to compile its
  shaders hands over to a fresh process that loads them from the driver's
  cache, so the compiler's memory is never held for the session.
- **Event-driven**, one thread, no polling: the audio stream, the control socket,
  config changes and Wayland all wake the same loop.
  
## Installation

Needs a Wayland compositor with `wlr-layer-shell` (Hyprland, Sway, river,
niri), OpenGL 4.3, and PipeWire.

```bash
curl -fsSL https://raw.githubusercontent.com/PatAmigo0/cavawall/main/install.sh | bash
```

Piped like that, the script clones the source to `~/.cache/cavawall/src` and
builds from there. Run the same line again to update: it pulls and rebuilds.
Or from a clone:

```bash
git clone https://github.com/PatAmigo0/cavawall
cd cavawall
./install.sh
```

Either way you need `git` and a Rust toolchain (`cargo`). `install.sh` builds, installs `cavawall` to `~/.local/bin` with its helpers in
`~/.local/lib/cavawall`, and copies the annotated
[`config.toml`](config.toml) to `~/.config/cavawall/` unless you already have
one. By hand:

```bash
cargo install --path . --root ~/.local
mkdir -p ~/.local/lib/cavawall
mv ~/.local/bin/{cavawallctl,cavawall-tune} ~/.local/lib/cavawall/
mkdir -p ~/.config/cavawall && cp config.toml ~/.config/cavawall/
```

Builds target the CPU they are built on (`target-cpu=native`). Packagers set
`RUSTFLAGS`, which takes precedence. An AUR package is planned.

## Usage

```bash
cavawall            # start the visualiser
cavawall tune       # edit the current wallpaper's figure
cavawall status     # what it is drawing
cavawall reload     # re-read the config, in place
cavawall refresh    # look again at the wallpaper, for a source it cannot watch
cavawall move DP-1  # move to another monitor; no name picks automatically
cavawall disable    # no bars on this wallpaper; enable brings them back
cavawall stop       # clear and exit
cavawall log        # what happened; log watch follows it live, log last-exit says why it last stopped
cavawall plugin     # install, reinstall, remove or check the compositor plugin (Hyprland)
cavawall help       # everything else
```

Everything it prints also goes to `~/.local/state/cavawall/cavawall.log`, and
the reason the last instance stopped - a stop, a signal, an error, a crash -
to `last-exit`, so a failure is still readable when it happened with no
terminal attached.

Stop it with `cavawall stop` or SIGTERM. Don't use SIGKILL because the exit path clears
the surface, and a hard kill can leave the last frame on the wallpaper.

### Starting with the session

Where the session is systemd's - uwsm, or a display manager that starts
`graphical-session.target` - make it a user service:

```bash
cavawall service install   # write the unit for this binary, enable, start
cavawall service remove    # disable it and delete the unit
```

systemd then starts it with the session, restarts it after a crash (giving up
after five failed starts in a minute), stops it cleanly at logout, and keeps
its output in `journalctl --user -u cavawall`. `cavawall start` and `restart`
go through the service once it is installed. The AUR package ships the same
unit in `/usr/lib/systemd/user/`, so there `systemctl --user enable --now
cavawall` is enough.

Anywhere else, start it from the compositor:

```lua
-- Hyprland
hl.on("hyprland.start", function()
    hl.exec_cmd("cavawall")
end)
```

```
exec cavawall                        # Sway
spawn-at-startup "cavawall"          # niri
```

Started that way it runs the same, but nothing restarts it after a crash;
`cavawall start` brings it back.

Hyprland launched from a tty or a plain greeter entry (Caelestia's setup, for
one) never activates `graphical-session.target`, which is why `service
install` refuses there. You can keep the service without uwsm by giving
Hyprland a target of its own. `graphical-session.target` won't start on
request, but it comes up as a dependency of this one and stops once nothing
needs it:

```ini
# ~/.config/systemd/user/hyprland-session.target
[Unit]
Description=Hyprland session
BindsTo=graphical-session.target
Wants=graphical-session-pre.target
After=graphical-session-pre.target
```

```lua
hl.on("hyprland.start", function()
    hl.exec_cmd("systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE XDG_CURRENT_DESKTOP"
        .. " && systemctl --user start hyprland-session.target")
end)

hl.on("hyprland.shutdown", function()
    os.execute("systemctl --user stop hyprland-session.target")
end)
```

The `import-environment` part matters: a unit started by systemd only sees
systemd's environment, and without `WAYLAND_DISPLAY` there cavawall has no
compositor to connect to. Log in again after adding both, then run `cavawall
service install`.

On Hyprland, skip the layer's map animation, or a restarted shell can strand
it mid-fade:

```lua
hl.layer_rule({ match = { namespace = "cavawall" }, no_anim = true })
```

## Configuration

`~/.config/cavawall/config.toml` holds the defaults; `cavawall tune` writes
per-wallpaper settings to `wallpapers/<key>.toml` beside it. The annotated
[`config.toml`](config.toml) documents every key.

| key | meaning |
|---|---|
| `general.mode` | `bars`, `circle` or `curve` |
| `general.framerate` | frames per second |
| `general.preferred_output` | monitor name; omit to prefer an external monitor over the laptop panel |
| `general.outputs` | `all` draws on every monitor from one process; omit for one |
| `general.skip_outputs` | monitors `all` leaves out, by name |
| `general.output_settings` | with `all`: `wallpaper` (default) gives each monitor its wallpaper's settings, `same` gives every one the first's |
| `general.gl_driver` | `nvidia` or `mesa`: load only that EGL driver; on NVIDIA this skips Mesa and its LLVM, a quarter of cavawall's memory |
| `general.on_fullscreen` | `move` off a monitor a fullscreen window covers, `pause`, or `ignore` (default); Hyprland, or any compositor with foreign-toplevel |
| `general.channels`, `general.mono_option` | `mono` for one sweep across every bar; stereo mirrors the halves |
| `general.audio_source` | what to capture: `<sink>.monitor` or a source; omit for the default output |
| `general.sleep_timer` | seconds of silence before the analysis sleeps; the first sound wakes it at once |
| `general.sharp` | `true` (default) draws a scaled monitor at its own pixels, so edges stay sharp; `false` draws the logical size and lets the compositor scale it up, softer and 1/scale² the pixels |
| `bars.amount`, `bars.gap`, `bars.max_height` | count, gap as a fraction of a bar, height |
| `bars.left`, `bars.span`, `bars.baseline`, `bars.grow` | place the row anywhere; `grow = "down"` hangs it |
| `bars.radius`, `bars.blocks`, `bars.mirror`, `bars.gradient` | styles |
| `bars.opacity`, `bars.matte` | alpha, and flattening the gradient toward its own mean |
| `bars.reveal`, `bars.reveal_pulse`, `bars.reveal_dir` | x-ray amount, follow the beat, where picked pictures are kept |
| `circle.*` | size, hole, alpha ramp, anchor and margins, or `position` |
| `curve.path`, `curve.occluder` | paths, and the named shapes that hide them (`cut_by`); a path's own `bars` is exact, the rest share `curve.bars`; `tension` per point turns a corner |
| `curve.height`, `curve.width`, `curve.gap` | a full bar's reach and width as fractions of the output, or a `gap`, a fraction of a bar as in `bars.gap`, that sizes bars from their spacing; each also per path |
| `colors.*` | gradient stops, base to tip; a wallpaper's own `colors`, or a curve path's, replaces them there |
| `disabled` | in a wallpaper's file: no bars, no cava while it is on screen (`cavawall disable`) |
| `scheme.colors`, `scheme.bars` | follow the live palette, and the shell's bar count |
| `scheme.source`, `scheme.path` | where the palette comes from: `caelestia`, `pywal`, or any JSON `file` |
| `wallpaper.source`, `.path`, `.command` | how it knows the wallpaper: `caelestia`, `swww`, `waypaper`, a `file` holding the path, or a `command` (then `cavawall refresh` after a change) |
| `smoothing.*` | passed to cava |
| `notify.*` | desktop notifications for errors, crashes, starts and stops, and how they are sent |

`CAVAWALL_OUTPUT=<name>` overrides the monitor without touching the file,
`CAVAWALL_DEBUG=1` reports placement and the exact config handed to cava, and
`CAVAWALL_LOG_DIR` moves the log.

A named monitor that is not connected maps nothing, rather than falling back
to one you did not ask for.

## How it works

cavawall spawns cava with raw 16-bit output and reads it from a non-blocking
pipe. Each frame's heights go straight to the GPU as per-instance data; the
bars are one instanced draw of a unit quad, shaped by the figure's shader. The
surface is a layer-shell layer sized to the figure, not the whole output, and
frames are paced by the compositor's frame callbacks.

Occluders, placement and the x-ray crop are computed once per configure. The
bar count and the figure are fixed at startup; changing either re-executes in
place, keeping the pid.

## License

GPL-3.0-or-later ([`LICENSE`](LICENSE)). Upstream was MIT; its notice is kept
in [`LICENSE.MIT`](LICENSE.MIT), covering the code inherited from it.
[`src/cava.rs`](src/cava.rs) ports cava's analysis, under cava's MIT notice in
[`LICENSE.cava`](LICENSE.cava). Releases
up to and including `61be695` were published under MIT and stay available
under those terms.
