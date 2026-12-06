# Effects over other programs' windows

Visual effects the compositor draws on windows of **any** client (a
terminal, a browser, an X11 program), chosen by the person through window
rules: blur behind translucent windows, rounded corners that clip the
client's content, shadows, dimming and tint of unfocused windows, opacity,
and a WGSL window shader of their own. VictiDE's own scenes have done most
of this for themselves through `limen_materials_v1`; this is the same for
programs that know nothing of VictiDE.

In (limen, limen-protocols, metator, victi-config,
victi-settings, victi-session). Approved as the last feature before
0.3.0.

## Who decides, who draws

- **The person** writes rules (`[[rules]]` in `metator.toml`) and global
  defaults (`[effects]`), or changes a window live with
  `metator msg window-effect …`; the Settings app's Windows page writes the
  same keys.
- **metator** owns the rules. It resolves, per window and per state
  (focused or not, floating or tiled, fullscreen or not, the mode), the
  values to draw and sends them to limen over `limen_window_management_v1`.
  It remembers live changes across its restarts in the window's tag, as it
  remembers the rest of a window's state.
- **limen** draws what it is told, nothing more. It holds no rules and
  makes no policy: no "dim when unfocused" in limen, only "dim this window
  by 0.2". A client can never ask for effects for itself: the requests
  exist only on the window manager's objects, which only the window
  manager's connection sees (`limen_window_manager_v1` is privileged, see
  architecture.md, Trust). A sandboxed client (a security context) has no
  way to reach them, nor to reach metator's socket inside its sandbox.

## The protocol: a capability within revision 6

`limen_window_management_v1` gains the capability bit `window_effects`
(32) within the sixth revision, as `pointer_regions`, `workspaces`,
`toplevel_management` and `output_details` were added:

- `limen_window_v1.get_effects(new_id limen_window_effects_v1)`, the last
  request of `limen_window_v1`;
- `limen_window_manager_v1.create_window_shader(new_id
  limen_window_shader_v1, fd source, uint size, uint flags)`, the last
  request of the manager;
- two new interfaces at version 6: `limen_window_effects_v1` (requests
  only: `destroy`, `set_corner_radius`, `set_shape_outset`, `set_shadow`,
  `set_blur`, `set_dim`, `set_color`, `set_shader`; all "update state":
  they apply together at the update's `update_finish`, with one frame) and
  `limen_window_shader_v1` (request `destroy`; events `ready` and
  `failed(message)`).

Why not a seventh revision: every addition is a request at the end of its
interface (no opcode moves) or a new interface, and the only new events are
on objects that only a window manager that knows them can create, so
`enable_features` is not needed either. A sixth-revision pair from before
keeps working in both directions:

| limen | metator | What happens |
|---|---|---|
| with `window_effects` | with it | effects as configured |
| with `window_effects` | 0.2.4 / main before this | metator never makes the objects; windows look as before |
| without it (main before this) | with it | metator sees no bit and sends none of the new requests; opacity (which is the node's, below) still works; `[effects]` and rule effects other than opacity are logged once as not available |

A revision bump would have forced the upgrade of both together for no
gain, and the revision check would have refused the older partner
outright.

### What the requests mean

All values are in the window's logical pixels (fixed point) and are drawn
scaled with the node (box fitting, scale), so a window animating its scale
keeps its effects in proportion. Defaults (a new effects object): nothing.

| Request | Effect | Off |
|---|---|---|
| `set_corner_radius(tl, tr, br, bl)` | the window's content (its main surface and subsurfaces) is clipped to the window geometry with these radii, antialiased; intersected with the node's clip | all 0 |
| `set_shape_outset(left, top, right, bottom)` | the shape shadow and blur use is the window geometry grown by these (the window manager's server-side frame around the content); not the clip | all 0 |
| `set_shadow(color, radius, dx, dy, spread)` | a Gaussian shadow (σ = radius / 2) of the shape (geometry + outset, with the corner radii), moved by (dx, dy), grown by spread, under every surface of the window; cut out under the shape itself, so a translucent window does not show its own shadow through it | color alpha 0 or radius and spread 0 |
| `set_blur(sigma, tint, saturation)` | glass under the window's content: the shape blurred at σ (built-in glass, the output's ladder), tinted, the backdrop's saturation; drawn only where the window's pixels let it through (opaque regions and opaque buffers cull it as any glass) | sigma 0 |
| `set_dim(amount, color)` | every surface of the window (content, subsurfaces, popups, decorations) mixed towards `color` by `amount` | amount 0 |
| `set_color(saturation, brightness, tint)` | every surface of the window: saturation around its luminance, brightness multiplied, then mixed towards `tint` by the tint's alpha | 1, 1, alpha 0 |
| `set_shader(shader or null)` | the window's picture drawn through the shader (below) | null |

Colours are `0xAARRGGBB`, sRGB-encoded channels, straight alpha, as
`limen_materials_v1` takes them; the work is done in linear light.

**Opacity** is not a new request: it is the node's (`limen_node_v1.set_opacity`),
which already applies to the whole window (content, subsurfaces, popups,
decorations, and their glass), animates with the node's spring, and
exists in every limen of the sixth revision. metator sends the active or
inactive value as focus moves. So popups and subsurfaces follow their
toplevel's opacity, and there is one opacity, not two to multiply.

### Window shaders

`create_window_shader` reads a WGSL function from a file the window
manager opened (metator opens the file named in the rule, inside the
person's config directory), checks it and makes a pipeline; one shader
object serves any number of windows (the pipeline is shared). The
function:

```wgsl
fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32>
// struct WindowEffect { size: vec2<f32>, time: f32, scale: f32 }
// window_picture(coords) -> vec4<f32>: the window as drawn, premultiplied,
// linear light; coords 0..1 across the window geometry, outside it the
// margin (a quarter of the size each side) for shadows and spill.
```

The same subset and limits as material shaders (`docs/material-shaders.md`):
no entry points, resources, overrides or `limen_` names; naga validates the
whole module; `for` loops counted to at most 64 steps, 256 nested;
`loop`/`while` refused; at most 16 `window_picture` reads per pixel; the
source at most 64 KiB, a regular file or memfd. `w.time` is seconds since
the shader was made **only** when the flag `animated` was given; otherwise
it is always 0 and the shader is drawn only when something changes.

- **Watchdog**: the GPU time of its passes is measured with the material
  shaders' watchdog (same timestamps, same budget, `--material-budget`,
  default 6 ms, 3 of the last 10 frames); over it, the shader is switched
  off for every window using it, `failed("…over budget…")` goes to the
  window manager (metator turns it into a desktop notification and a log
  line), limen logs it once and writes `window error …` to the status file
  `<socket>.shaders` that the Settings app shows. A switched-off shader is
  not tried again until the window manager makes it again (metator does
  when the file changes).
- **Animated** shaders keep frames coming only while a window using one is
  drawn on an output and not entirely covered by opaque windows
  (`scene::occlusion`); off-screen, on a hidden workspace, minimized,
  covered, behind the lock or with the output powered off, they ask for
  nothing. Reduced motion freezes `time` at 0.
- **Drawn** through the window animation layers
  (`render::effects::EffectLayers`): the window's surfaces and their glass
  are composed into the output's offscreen picture, then the shader draws
  it into the working image. This costs: frames with a window shader
  repaint in full and cull nothing (as frames with animations always did),
  and the output keeps its two animation layers while such a window is on
  it (accounted as `effects`, below).
- While an open, close or resize animation runs on a window, the animation
  shader draws it instead of the window shader (one shader per window and
  frame); the other effects are part of the picture both draw.

## Drawing: one place per effect

| Effect | Where | Scene / frame |
|---|---|---|
| corners | compose pass, the quad's rounded clip (`QuadClip`) | `SceneSurface::fx.clip_shape` in surface-local pixels; combined with the node's clip in `frame::prepare_surface` |
| dim, colour | compose pass, per quad (`QuadFx`), after decoding to linear, before premultiplying by opacity | `SceneSurface::fx.color` |
| shadow | compose pass, a quad of its own (mode `shadow`: an analytic Gaussian of a rounded rectangle, no texture read), right before the window's lowest surface | `SceneSurface::fx.shadow` on that surface; `SurfaceKey::Shadow` in the damage description |
| blur | material pass: one built-in glass region added under the content's lowest surface (`MaterialRegion::window_blur`) | `SceneSurface::fx.blur` |
| shader | effect pass (`EffectPass`), a `FrameEffect` of kind `Window` with the shader's id | `Scene::frame_effects` |

Every value is part of the frame description the damage tracker compares
(`DrawnSurface::fx`, the shadow's own entry, the glass region), so a change
of effect repaints exactly what it touches, and nothing at rest.

## Correctness

- **Damage stays exact.** Corners, colour and shadows are per-pixel
  functions of the quad's values; the shadow's quad covers its whole reach
  (3 σ past the shape and offset), so moving or changing it damages where
  it was and is. Blur is ordinary glass: what changes behind it damages the
  region (the glass's dependency area), and the capture is updated where it
  changed. `LIMEN_VERIFY_DAMAGE=1` runs over the new tests.
- **Input is unchanged.** The corner clip is only drawn: hit testing uses
  the surfaces' input regions and the node's clip as before
  (`Scene::surface_under`), so a click in a rounded-off corner still
  reaches the window, as on every compositor that rounds corners.
- **Captures.** An output's capture and screencopy equal its frame, effects
  included (what the person sees). A **window's** capture
  (`ext-image-copy-capture` of a toplevel) draws the client's own surfaces
  without any effect (`Scene::window_alone`: no blur, shadow, clip, colour
  or shader), over nothing: a translucent window captured alone never shows
  what is behind it. Tested (`tests/capture/effects.rs`,
  `a_window_with_effects_captured_alone_shows_only_its_own_pixels`).
- **The lock.** While locked only lock surfaces are drawn
  (`Scene::visible_surfaces`), so no window, no shadow, no glass under a
  window and no window shader is drawn or sampled; `frame_effects` makes
  none while locked, so an animated window shader asks for no frame. The
  effects state stays in the scene and comes back at unlock. Tested
  (`nothing_of_a_window_with_effects_is_drawn_while_locked`): every pixel
  of the locked frame is the lock surface's, no window shader is drawn and
  no backdrop read after the lock, and no frame comes from the shader.
- **Fullscreen.** metator sends no effect for a fullscreen window unless
  `[effects] fullscreen = true`; a window with no effect is drawn exactly as
  before, so direct scan-out takes it as before. Tested
  (`a_full_screen_window_without_effects_is_still_scanned_out`): the
  frame's scan-out quads with an effects object at nothing (what metator
  sends a fullscreen window) equal those without one, and
  `backend::drm::planes::direct_scanout` takes them (the window's quad
  standing for an opaque dmabuf: lavapipe exports none); rounded corners
  or dim make it refuse, and taking them away makes it take the frame
  again.
- **X11.** xwayland-satellite's windows are toplevels like others and match
  rules by their class (app id) and title. Override-redirect windows (menus,
  tooltips placed by the program) come as popups of their toplevel or as
  toplevels metator marks self-placed (`crate::x11`): metator gives a
  self-placed window no effects unless a rule names it with
  `override_redirect = true`; popups follow their toplevel's opacity, dim
  and colour, and are not clipped (a menu reaching past the window stays
  whole) and get no shadow or blur of the toplevel's.
- **Subsurfaces** follow the content: clipped by the corners, coloured,
  dimmed; **popups** are coloured and dimmed but not clipped.
- **Animations.** Open, close and resize shaders compose the window's
  picture from the same quads, so they see the effects once (a closing
  window's snapshot keeps the effects it was drawn with); the window shader
  pauses for their length. The node's opacity multiplies everything once.
- **HDR and colour management** do not exist yet (`docs/color.md`). When
  they come, revisit: the dim/tint/saturation maths assume linear light in
  sRGB primaries with 1.0 as white (a PQ output needs them in the output's
  reference white, and tint colours converted from sRGB); the shadow's
  colour likewise; blur is in the working image's linear light and follows
  it; window shaders see linear sRGB and would need to be told the working
  space.

## Cost

Measured numbers are in the tables at the end (lavapipe, the build host);
**a real card differs**, by an order of magnitude in absolute terms.

- **Idle**: effects add no timer and no frame. A window with effects at
  rest is drawn when it or what is behind it changes, as without them
  (`tests/perf/window_fx.rs`: six windows with blur, corners and shadows,
  ten seconds at rest, no frame and no more wake-ups than without; an
  animated window shader runs only while a window using it is shown,
  `tests/materials/window_fx.rs`).
- **Opaque window, no effect**: nothing changes in its draw (same quad,
  same pipeline; the colour transform is skipped by a flag), and with
  effects configured for other windows only those pay.
- **VRAM**: blur under any number of windows shares the output's glass
  ladder (one per output, as for every glass; no per-window ladder). It
  makes the ladder exist on an output that would otherwise have none (37
  MiB per 1080p output without the finest levels, which a blur of σ ≥ 2 px
  never asks for). Shadows, corners, dim and colour take no memory (a
  handful of bytes per quad). A window shader keeps the output's two
  animation layers (2 × the working image: 2 × 17 MiB at 1080p) while a
  window using it is on that output; they go with the first frame without
  one. Every image is in `gpu-memory` under its kind and owner; the
  1×1 texel the shadow quads bind is the renderer's (`blank texel`, 4
  bytes). `tests/perf/window_fx.rs` checks the bounds below on six
  windows; the standard scene of `tests/perf/vram.rs` stays within its
  bound.

### Measured (lavapipe, the build host, 2026-12-06)

`tests/perf/window_fx.rs`, release build: one 1280x720 output, a striped
full-screen window and six translucent windows of 380x300; every frame
painted in full (the damage tracker reset), medians of 60. The GPU time is
lavapipe's rasterizer on the processor (timestamp queries), on a shared
host under a load of 15 to 20: compare the two rows, not the numbers with
a card's.

| six windows | limen's CPU ms a frame | GPU ms a frame |
|---|---|---|
| no effect | 0.19 | 3.9 |
| blur (σ 12) + rounded corners + shadow each | 0.58 | 28.2 |

An earlier run under more load gave 5.9 and 37.3 GPU ms. Almost all of
the difference is the blur: its ladder is built for the whole output once
a frame and each window's glass reads it, and lavapipe pays per pixel; the
shadow is one more quad per window and the corners a few instructions.
Real frames are rarely full repaints: with damage tracking, a frame where
one window changes redraws its damage and what blur reaches from it.

| six windows, 1280x720 | output images MiB | allocated MiB |
|---|---|---|
| no effect | 7.0 | 23.4 |
| blur, corners, shadow | 22.8 | 39.2 |
| and an animated window shader | 36.9 | 47.1 |

At rest (ten seconds, six windows with blur, corners and shadows): no
frame, and the loop's thread woke no more often than without effects.

## Not done, and why

- No per-window blur ladder or "blur only behind the window" capture: the
  output's ladder is shared, by design.
- Animated transitions of effect values (a dim fading in): values change in
  the frame of their update; opacity, which is the node's, does animate.
- Window shaders in window captures and in views (`limen_view_v1`): views
  and captures show the client's pixels.
- Effects on layer-shell surfaces and the window manager's shell surfaces:
  out of scope (those clients use `limen_materials_v1`).
