# cavawall Hyprland plugin

| Install | Or by hand |
|---|---|
| `cavawall plugin install`, from a terminal: hyprpm adds, enables and loads it | `cavawall plugin install --build`: this checkout's, for the session |

`cavawall plugin status` says whether hyprpm has it, the commit hyprpm built
it from, whether Hyprland loaded it and whether cavawall draws through it.
hyprpm builds a repository only when it is added, so `reinstall` takes it
out and adds it again, building the newest commit, and loads that in place
of the old; `remove` unloads it and takes it out of hyprpm. `--dry-run`
prints the commands instead. A plugin hyprpm
enables loads at login only where the session runs `hyprpm reload`. After
install, cavawall checks Hyprland really mapped it, since `hyprpm reload` can
report a plugin loaded that Hyprland refused, says why when it did not, and
says whether the running cavawall draws through it: a cavawall and a plugin
built for different protocol versions turn each other down.

cavawall connects when the plugin's socket appears, whether at its own start
or later, once for each monitor it draws on, and draws on its own surfaces
while there is none or after the plugin goes away (`general.plugin = false`
keeps the surfaces regardless).
`cavawall status` says which and why: `presenter`, `plugin`, and
`plugin_file`, the file Hyprland loaded, marked when it has been rebuilt
since.

On Hyprland, cavawall can hand its drawing to this plugin. cavawall keeps
capture, analysis and placement; the plugin runs the program cavawall sends
inside Hyprland's own frame, after the wallpaper. cavawall then attaches no
buffer, makes no EGL context and loads no GPU driver: the per-frame swap
(most of a frame's CPU on i915) and the driver's memory both go. In a
nested Hyprland on Mesa its resident memory fell from 61 to 11 MB.

## Protocol

`protocol.hpp` is the whole contract. cavawall connects a sequenced-packet
socket to `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.cavawall.sock`
for each monitor and sends one `MSG_SETUP` on it with three descriptors
attached: a memfd holding the scene (shader sources, uniforms, storage
buffers, textures), a memfd holding a ring of height slots, each with the
boxes its frame changed, and an eventfd it writes after each frame. The
plugin damages those boxes, or the whole region when a slot says so or the
ring has lapped what it had not read. cavawall closes the scene's memfd once sent and
the plugin unmaps it once its GL objects hold what it carried, so the
kernel frees it; only the heights stay mapped on both sides. A new setup
replaces the old; closing the socket clears the bars. A connection from another process replaces every one the last
process had, so one cavawall draws at a time. The plugin closes a socket
when it refuses a setup or cannot build it, and cavawall goes back to its
surface. It refuses a setup of another protocol version, whatever its
length, one whose memory is not sealed against shrinking, and one that
names anything outside the memory, past its bounds or smaller than GL
reads, so a broken cavawall cannot crash the compositor. It draws only
inside the frame's damage, as Hyprland's own elements do. After each setup
and whenever that monitor turns off or on, it sends `MSG_MONITOR`, and
cavawall stops capture while none of its monitors shows anything.

- Shaders are GLSL ES 3.20. Attribute 0 is the unit quad
  `[0,1, 1,1, 0,0, 1,0]` and attribute 1 one normalised u16 height per
  instance, as cavawall's own shaders read them.
- The framebuffer's row 0 is the top and its pixels are the monitor's as
  it is seen, whatever its transform: Hyprland turns the frame after its
  passes. A vertex shader multiplies `gl_Position.y` by `FlipY`, and a
  fragment shader maps `gl_FragCoord` back onto the surface with `FragMap`
  (`plugin::es_source` adds both).
- The region is in logical pixels from the monitor's top left; the plugin
  draws it at the monitor's scale. `pixelW` and `pixelH` are its size in
  the pixels the shaders count in, the monitor's own when cavawall draws
  sharp, and `FragMap` maps onto those.

## State

- [x] Plugin: socket, shared memory, frame wakeups, damage, a pass element
  drawing any program, GL state saved and restored. Verified in a nested
  Hyprland with a test driver.
- [x] cavawall: hands the plugin its program as GLSL ES and everything it
  draws with, described on the CPU (`scene.rs`) rather than read back from
  GL: uniforms, storage buffers, the occluder mask and the reveal image.
  Bars, circle and curve verified in a nested Hyprland; cavawall's own CPU
  there fell from about 16 to 3 ms/s.
- [x] hyprpm manifest.
- [x] No EGL in plugin mode. When the plugin goes, cavawall starts again
  and draws on its surfaces.
- [x] Capture pauses while every monitor is off; a setup with the same
  shaders reuses a compiled program.
- [x] A scene's memory goes once GL holds it, an occluder mask's 4.6 MB on
  a 1920x1200 curve among it: on two monitors in a nested Hyprland,
  cavawall's resident memory fell from 18 to 6 MB and Hyprland's by 12 MB.
- [x] Every monitor at once, one connection each, and every monitor
  transform: all eight match cavawall's own surface in a nested Hyprland.
