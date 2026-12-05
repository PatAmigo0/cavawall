# cavawall Hyprland plugin

| Install | Or by hand |
|---|---|
| `cavawall plugin install`, from a terminal: hyprpm adds, enables and loads it | `cavawall plugin install --build`: this checkout's, for the session |

`cavawall plugin status` says whether hyprpm has it, whether Hyprland loaded
it and whether cavawall draws through it; `remove` unloads it and takes it
out of hyprpm. `--dry-run` prints the commands instead. A plugin hyprpm
enables loads at login only where the session runs `hyprpm reload`. After
install, cavawall checks Hyprland really mapped it, since `hyprpm reload` can
report a plugin loaded that Hyprland refused, and says why when it did not.

cavawall connects when the plugin's socket appears, whether at its own start
or later, and draws on its own surface while there is none or after the
plugin goes away (`general.plugin = false` keeps the surface regardless).
`cavawall status` says which and why: `presenter`, `plugin`, and
`plugin_file`, the file Hyprland loaded, marked when it has been rebuilt
since.

On Hyprland, cavawall can hand its drawing to this plugin. cavawall keeps
capture, analysis and placement; the plugin runs the program cavawall sends
inside Hyprland's own frame, after the wallpaper. cavawall then needs no
surface, no EGL context and no GPU submission of its own: the per-frame
swap (most of a frame's CPU on i915) and Mesa's memory both go.

## Protocol

`protocol.hpp` is the whole contract. cavawall connects a sequenced-packet
socket to `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.cavawall.sock`
and sends one `MSG_SETUP` with two descriptors attached: a memfd holding
everything (shader sources, uniforms, storage buffers, textures, a ring of
height slots) and an eventfd it writes after each frame. A new setup
replaces the old; closing the socket clears the bars. The plugin closes it
when it refuses a setup or cannot build it, and cavawall goes back to its
surface. It refuses a setup of another protocol version, whatever its
length, one whose memory is not sealed against shrinking, and one that
names anything outside the memory, past its bounds or smaller than GL
reads, so a broken cavawall cannot crash the compositor. It draws only
inside the frame's damage, as Hyprland's own elements do. After each setup
and whenever its monitor turns off or on, it sends `MSG_MONITOR`, and
cavawall stops capture while nothing it sends could show.

- Shaders are GLSL ES 3.20. Attribute 0 is the unit quad
  `[0,1, 1,1, 0,0, 1,0]` and attribute 1 one normalised u16 height per
  instance, as cavawall's own shaders read them.
- The framebuffer's row 0 is the top and its pixels are the monitor's: a
  vertex shader multiplies `gl_Position.y` by `FlipY`, and a fragment shader
  maps `gl_FragCoord` back onto the surface with `FragMap`
  (`plugin::es_source` adds both).
- The region is in logical pixels from the monitor's top left; the plugin
  draws it at the monitor's scale. `pixelW` and `pixelH` are its size in
  the pixels the shaders count in, the monitor's own when cavawall draws
  sharp, and `FragMap` maps onto those.

## State

- [x] Plugin: socket, shared memory, frame wakeups, damage, a pass element
  drawing any program, GL state saved and restored. Verified in a nested
  Hyprland with a test driver.
- [x] cavawall: hands the plugin its program as GLSL ES and its GL state
  read back after every change (`plugin::Scene::capture`): uniforms,
  storage buffers, the occluder mask and reveal textures. Bars, circle and
  curve verified in a nested Hyprland; cavawall's own CPU there fell from
  about 16 to 3 ms/s.
- [x] hyprpm manifest.
- [ ] No EGL at all in plugin mode, for Mesa's memory: the surface and its
  context are still built, unshown, so they can take over. Needs the setup
  described without GL, and the curve mask rasterised on the CPU (the GL
  path XORs with `glLogicOp`, which GLES lacks).
- [ ] Monitor transforms other than normal; pausing capture while the
  plugin's monitor is off.
