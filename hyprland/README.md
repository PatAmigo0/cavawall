# cavawall Hyprland plugin

| Build | Load |
|---|---|
| `make` (needs Hyprland's headers: `hyprpm update`) | `hyprctl plugin load $PWD/cavawall.so` |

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
replaces the old; closing the socket clears the bars.

- Shaders are GLSL ES 3.20. Attribute 0 is the unit quad
  `[0,1, 1,1, 0,0, 1,0]` and attribute 1 one normalised u16 height per
  instance, as cavawall's own shaders read them.
- The framebuffer's row 0 is the top: a vertex shader multiplies
  `gl_Position.y` by the `FlipY` uniform the plugin sets.
- The region is in monitor pixels from the top left.

## State

- [x] Plugin: socket, shared memory, frame wakeups, damage, a pass element
  drawing any program, GL state saved and restored. Verified in a nested
  Hyprland with a test driver.
- [ ] cavawall: a backend that describes its GL setup (uniforms, storage
  buffers, textures) instead of uploading it, so the same values reach the
  GL path or the plugin.
- [ ] cavawall: no EGL and no layer surface when the plugin answers;
  GLES variants of the bar, circle and curve shaders; the curve occluder
  mask rasterised on the CPU (the GL path XORs with `glLogicOp`, which GLES
  lacks).
- [ ] Monitor transforms other than normal; hyprpm manifest.
