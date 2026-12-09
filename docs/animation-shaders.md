# Window animation shaders

Opening, closing and resizing a window drawn through a WGSL function the
user writes (`[motion.shaders]` in `limen.toml`), instead of only the
springs limen has. This file was written before the code (the estimate);
"Built" at the end says what the code does and where it differs.

## What there is today (read from the code, main 18712d2)

**Who animates.** limen does. metator only chooses the motion: it gives
every window node the window spring (`metator/src/motion.rs`, stiffness
800, damping 1) and sets targets (position, size by proposal, scale,
opacity, clip) through `limen_window_management_v1` revision 6; limen
moves each `Animated` value (`motion/target.rs`: closed-form springs,
cubic Béziers, direct mode) and samples it at each output's presentation
time. `[motion]` in `limen.toml` (`enabled`, `spring_stiffness`,
`damping_ratio`) is the default motion of new targets
(`config::motion`); `reduced_motion` in `victi.toml` turns it into a cut.

**Opening.** There is no open animation. A new window is held hidden by
metator until its frame (a decoration made by metator's embedded scaena
scene) has its first picture at the window's size, then shown in one
update (`metator/docs/architecture.md`, "A new window shows with its
frame"). A node's first position and size apply without motion
(`Animated::set_target` on an uninitialised value), so the window simply
appears.

**Closing.** There is no close animation and no snapshot. On
`xdg_toplevel.destroy` (`protocol/xdg.rs`, `toplevel_destroyed`) the node
is removed from the scene with its decorations; the next frame does not
draw it. Its client buffers are not freed early: the surface's texture
goes to the `Retirement` and is released once the GPU finished the frames
already submitted, so a window closing while a frame is in
flight is safe, but nothing keeps its picture for later. A client that
dies has its objects destroyed in id order: the `wl_surface` before its
`xdg_toplevel`, so the surface's destruction hook
(`render::import::surface_destroyed`) retires the texture first. A
window unmapped by a null buffer loses its texture in the commit
(`render::import::surface_committed`).

**Resizing.** A commit with a new content size is held (a smithay commit
blocker, `wm::window_pre_commit`) until metator's update that reports it,
so the old buffer stays on screen; at `update_finish` it applies and the
node's box springs from the old size to the new one, the new buffer
stretched into the moving box ("box fitting", `Scene::transform`). The
old picture is gone at that moment: the commit retires its texture. The
only moment both are known is the window's pre-commit hook: the commit's
pending state is the new picture, the current state is still the old
one, whole (subsurfaces, decorations, glass state included).

**How a window is drawn.** `Scene::visible_surfaces` lists surfaces back
to front; a window node gives, contiguously: decorations below (metator's
frame, its glass, its shadow), the content and its subsurfaces (the
node's clip applies to these only), decorations above, the popups of the
content and of the decorations. Each is one quad (`frame::prepare_surface`:
its texture, rectangle, UV map, opacity, clip, glass regions mapped like
the surface). `material::plan_layers` cuts the list into compose steps,
backdrop captures and glass draws; `plan_repaint` limits each to the
damaged pixels and drops what opaque quads cover; `encode_layers` records
it into the output's linear `Rgba16Float` working image (premultiplied
alpha, linear light: client pixels are sRGB-encoded and decoded in the
compose shader); `present` writes the output's format. A window is
therefore never one picture: node opacity multiplies each surface
(`architecture.md`, last "Open" item), and glass reads a capture of the
working image below its surface.

**Direct scan-out** (`--drm-direct-scanout`, off by default) puts one
full-screen client buffer on the primary plane when the frame's quads
allow it (`backend::drm::planes::direct_scanout`).

## What niri does (public documentation)

niri's `window-open`, `window-close` and `window-resize` animations take
a `custom-shader`: a GLSL function (`open_color(coords_geo, size_geo)`,
`close_color(...)`, `resize_color(coords_curr_geo, size_curr_geo)`)
whose coordinates are in the window geometry (0 to 1 across it), with the
window drawn into an offscreen texture (`niri_tex`), a matrix from
geometry to texture coordinates, the progress clamped and not, a random
seed, and for resize the previous and next textures with their own
matrices. That is the idea taken here; the interface below is our own,
in WGSL and in linear light, and nothing of niri's code is used.

## Design

### Who triggers, who owns the timeline

limen, without a protocol change. Every trigger is something limen
already sees:

| Animation | Starts when | Picture | Timeline |
|---|---|---|---|
| open | a window is drawn for the first time (placed, mapped, not hidden; again after an unmap and a new map) | the live window, drawn every frame | `open_duration` along `open_curve` (or the `[motion]` spring) |
| close | the toplevel is destroyed, its root surface is destroyed (a client that dies), or it unmaps (null buffer) while it was shown | a snapshot taken right then | `close_duration` along `close_curve` |
| resize | a commit with a new content size, of a shown window whose box then moves to the new size | old: a snapshot taken in the pre-commit hook; new: the live window | the node's own size motion: progress is how far the box went from the old size to the new one |

metator keeps owning placement and springs, and needs no change: it
holds a new window hidden until its frame is drawn, which is exactly when
the open animation should start, and a frame (a decoration) is part of
the window's picture. A window manager cannot yet ask limen to skip an
animation for one window (a launcher's popup-like window, say); if that
is ever needed it is the smallest addition: one request on
`limen_node_v1` in a new revision ("since 7", `set_effects(mask)`). It is
not added now.

Not during an interactive resize (a pointer operation under way): every
commit would start a new animation.

### The picture: one image per animated window

During an animation a window is drawn as one picture: everything its
node draws (decorations below and above, content, subsurfaces, popups,
their glass) goes into an offscreen *layer* instead of the working image,
and the user's shader then draws the layer into the working image at the
window's place in the stacking order, premultiplied over what is there.

- **Layers** are `Rgba16Float` images the size of the output's working
  image (two: the picture, and for resize the old picture), made when a
  frame on that output has an animation and dropped by the first frame
  without one. Animations in one frame run one after the other in
  stacking order, so two layers serve any number of them (each is
  cleared before the next). At 1920 × 1080: 2 × 16.6 MB while something
  animates, nothing at rest.
- **Glass is right**: a glass region of the window draws into the layer
  from a capture of the working image, which at that point holds exactly
  what is behind the window, so the picture is the window as it would be
  on screen, frosted backdrop included; the shader moves or fades that.
  The one thing that differs: glass of the window that lies over the
  window's own lower surfaces does not see them during the animation
  (they are in the layer, not in the working image).
- **Frames with an animation repaint in full**, with opaque-cover culling
  off, and so does the first frame after; the damage tracker is not
  taught effects. This keeps every frame exact (`LIMEN_VERIFY_DAMAGE`
  holds) for the third of a second an animation lasts.
- **Direct scan-out** is not used on an output while it has an
  animation; at rest nothing changes.
- **Idle cost**: no layer, no snapshot, no pipeline work; one check of
  an empty list per frame, and no frames are made at rest anyway.

### Snapshots (close, and the old picture of a resize)

A snapshot is the window's surfaces as they are at that moment, kept as
what the renderer needs to draw them again without the client: for each
surface, a clone of its `SurfaceTexture` (shared GPU objects; for a
dmabuf it also holds the client's buffer, so the client does not get the
buffer back before the snapshot goes), its rectangle relative to the
node's content corner, its UV map, alpha modifier, whether the node's
clip and confinement apply, and its material regions. No pixels are
copied and nothing is rendered at the moment of the snapshot.

- Close: placed where the window was drawn (frozen: position, box,
  scale, opacity, clip), at its place in the stacking order (below the
  node that was above it, else above every window).
- Resize: drawn with the node's moving box like the live window, so the
  old and new pictures are both stretched to the current box.
- **Bounded**: at most 4 closing snapshots (a fifth drops the oldest),
  one per resizing window; each goes when its animation ends, on device
  loss, when its output goes, and at `finish_motions` (motion nobody sees,
  the dark).
- **Never taken** when the kind has no shader, motion is off
  (`[motion] enabled = false`) or `reduced_motion` is on.
- A client that dies: its root surface's destruction hook takes the
  snapshot before it retires the texture; if the texture is gone already
  (a surface never drawn), there is no close animation.

### The interface

The user writes one function per animation, in WGSL:

```wgsl
fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32>
fn close_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32>
fn resize_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32>
```

limen adds, after the user's code (WGSL declarations may come in any
order, so line numbers in messages are the user's own):

```wgsl
struct WindowAnim {
    progress: f32,      // 0 → 1 along the curve, clamped
    progress_raw: f32,  // the same before clamping (springs and curves that overshoot)
    time: f32,          // seconds since the animation started
    seed: f32,          // a random number in [0, 1) per animation
    size: vec2<f32>,    // the window's geometry now, logical pixels
    size_from: vec2<f32>, // resize: the size before; else = size
    size_to: vec2<f32>,   // resize: the size after; else = size
    scale: f32,         // output pixels per logical pixel
}
fn window_picture(coords: vec2<f32>) -> vec4<f32>       // the picture (resize: the new one)
fn window_prev_picture(coords: vec2<f32>) -> vec4<f32>  // resize: the old one; else transparent
```

- `coords` is the pixel's position in the window geometry as drawn now:
  (0, 0) its top-left corner, (1, 1) its bottom-right. The function runs
  over the whole picture (frame, shadow, popups) and a margin of a
  quarter of the geometry on every side, so `coords` goes beyond 0..1.
  `window_picture(coords)` is the window as it would be drawn there,
  filtered bilinearly, transparent outside the picture.
- **Colour**: linear light (not sRGB-encoded), premultiplied alpha,
  0..1: what the pictures give and what the function returns. limen
  draws the result with `One, OneMinusSrcAlpha` over what is below, then
  encodes for the output as for everything else. A result that is NaN is
  drawn as transparent; alpha is clamped to 0..1 and colour to ≥ 0.
- **progress**: open 0 → 1 as the window appears, close 0 → 1 as it goes
  (so `close_color` at 0 shows the window whole), resize 0 → 1 from the
  old size to the new one.
- **Resize**: both pictures are stretched to the current geometry. The
  old one at its own size, anchored at the top-left corner, is
  `window_prev_picture(coords * anim.size / anim.size_from)`.
- Reserved names: `WindowAnim`, `window_picture`, `window_prev_picture`
  and everything starting with `limen_`.

### Checking a shader

At config load (and when a file changed, below), before it is ever used
on screen:

1. the user's source alone is limited to 64 KiB and must not declare
   entry points (`@vertex`, `@fragment`, `@compute`) or resources
   (`@group`/`@binding`, `var<uniform>`, `var<storage>`,
   `var<workgroup>`); `override` declarations are refused too;
2. it is parsed with limen's own declarations (naga's WGSL front end, the
   version wgpu uses), and the function for its kind must exist with the
   signature above;
3. the whole shader is validated (naga's validator, all checks);
4. the pipeline is created inside a wgpu error scope.

Any failure: the built-in behaviour is used for that kind (no shader:
open and close as today, resize as today), and **one** message is logged
at error level (`limen: [motion.shaders] open: open.wgsl:12:5: ...`),
once per change of the source, not per animation. Bounds checks stay on
(naga's defaults); a shader that loops forever hangs the GPU like any
shader would: that is the user's to fix, and a GPU reset then is device
loss, which limen survives (`docs/gpu-errors.md`).

**Where the session shows it.** limen has no channel to the shell for
configuration errors: the manual says errors of the four files go to the
logs and "no message appears on screen", and victi-settings shows a
banner only for files it reads itself. So limen writes the state of each
shader to a small file next to its lock state file,
`$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY.shaders` (one line per kind:
`open ok`, `close error MESSAGE`, `resize none`), rewritten when it
changes; victi-settings reads it and shows the last error under the
shader's row.

**Live reload.** A path's file is read again when its modification time
or size changed, checked when an animation of its kind is about to start
and when `limen.toml` changes: an edited shader is used from the next
animation. No file watcher.

**Device loss**: pipelines live in the renderer, which is made again on
a new device; they are made again from the checked sources at the next
animation. Snapshots of the lost device are dropped.

### Configuration

`limen.toml` (victi-config's `MotionConfig` gains a `shaders` table;
default: none, so nothing changes for anyone who does not write it):

```toml
[motion.shaders]
open = "shaders/open.wgsl"     # a path (relative to the config dir, or ~/, or absolute)
close = """                    # or WGSL inline: any value with a newline or a '{'
fn close_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {
    return window_picture(coords) * (1.0 - anim.progress);
}"""
resize = "shaders/resize.wgsl"
open_duration = 250            # ms, 50 to 5000
close_duration = 200
open_curve = "ease-out"        # linear, ease, ease-in, ease-out, ease-in-out,
close_curve = [0.3, 0.0, 0.8, 0.15]   # a cubic Bézier, or "spring" ([motion]'s)
```

`MotionConfig` stops being `Copy` (it holds strings now).

### Robustness, each with a test

| What | How |
|---|---|
| a shader that does not parse, has the wrong signature, declares entry points or bindings | refused at load; the built-in look; one error line; status `error` |
| a shader that validates but the GPU rejects the frame with it | the frame's retries draw without animations; that kind is switched off until its source changes, and reported |
| a broken file at start or on reload | as above; the rest of `limen.toml` applies |
| a file that changes | used from the next animation of its kind |
| reduced motion, `[motion] enabled = false` | no shader, no snapshot, no layer |
| device loss | pipelines made again; snapshots dropped |
| nothing animating | no layer exists (the debug state and stats count them) |

### Tests

- Unit (`render::effects::shader`): a good shader; a syntax error with
  its line; a missing function; a wrong signature; an entry point, a
  binding, an `override`; the three example shaders.
- Pictures (`tests/scenarios/effects.rs`, headless, manual clock, the
  stub client, fallback placement): open with an alpha ramp: the
  window's pixels at progress 0.25, 0.5, 0.75 have the expected mix with
  the background (within 2/255); close keeps drawing the window after
  the client destroyed it, fading, and is gone after the duration; resize
  blends the old colour into the new one; a broken shader: the window
  opens as without one, one error in the log and the status file; no
  layer at rest, before and after an animation; reduced motion takes no
  snapshot.
- Examples shipped in `examples/shaders/` (fade and scale, a glassy
  dissolve, a directional wipe), compiled by a unit test.

### Sizes (estimate)

| Part | Lines |
|---|---|
| victi-config: schema, curve parsing, defaults, docs, tests | ~300 |
| limen `render/effects/`: wrapping and checking (naga), pipelines, the effect pass | ~700 |
| limen scene: effects, snapshots, triggers, timeline | ~500 |
| limen frame: layers in `encode_layers`, ghosts as quads | ~300 |
| limen config, status file, debug state | ~200 |
| limen tests | ~600 |
| victi-settings section, victi-session manual | ~250 |

### Risks

- `encode_layers` and the repaint plan are the most tuned code of the
  renderer; effects go through them with full repaints only, so the
  partial-repaint logic stays as it is, but the layer targets are a new
  path through every glass step.
- Snapshot of a dying client: depends on destruction order (root surface
  first); covered by the root surface's destruction hook.
- Holding a dmabuf snapshot delays `wl_buffer.release` to a live client
  for the animation's length (bounded: the duration, at most 5 s).
- lavapipe only here: picture tests run on software Vulkan; the look and
  the cost on the RTX 4060 need eyes.
- Two full-size layers per output while animating; a 4K output: 2 ×
  66 MB for a quarter of a second.

### Not in this pass

- Animations of layer surfaces, popups alone, shell surfaces, workspace
  switches through a shader. (A workspace switch is drawn by the window
  manager moving its groups, metator's `docs/architecture.md`, "Switching
  workspace, drawn"; a shader for it needs a protocol request that tells
  limen a group's transition and its progress.)
- The unlock's fade (`lock-security.md`, invariant 3, *Transitions*) uses
  the close animation's timing, `close_duration` and `close_curve`, but no
  shader: the lock's picture is drawn as it is, with an opacity.
- A window manager choosing per window (no protocol change, above).
- Damage tracking inside an animation (frames with one repaint in full).
- An open that is interrupted by a close starts the close from the whole
  picture (the close does not know the open's progress).

## Built

The design above, with these differences and details:

- **Code**: `src/render/effects/shader.rs` (wrapping and checking, with
  naga 30, the version wgpu 30 uses), `src/render/effects/mod.rs`
  (`EffectPass`: pipelines, uniforms, the draw; `EffectLayers`;
  `Snapshot`; `FrameEffect`), `src/scene/effects.rs` (the animations under
  way and what a frame draws of them), `src/window_effects.rs` (the
  configuration, reloading, reporting, the triggers), `render/frame.rs`
  (snapshot quads, which quads go to a layer, full repaints) and
  `passes/material.rs` (`encode_layers` sends compose and glass steps to
  their target and runs a window's shader after its last quad).
- **Snapshots of a dying client.** Not in a destruction hook, as
  planned: smithay empties a surface's tree (its own entry included)
  before the hooks run, so nothing of the window could be walked there.
  The snapshot is taken in `CompositorHandler::destroyed` of the root
  surface, which smithay calls before that, or in `toplevel_destroyed`,
  whichever comes first (a client that dies has its objects destroyed in
  id order); a `WlSurface` handle keeps its state after its client is
  gone. A surface whose texture was already retired is left out.
- **The canvas** is the window's picture (every quad of it, glass
  included) united with the geometry grown by a quarter on each side, cut
  to the working image.
- **A resize** starts only when a snapshot was taken in the pre-commit hook
  of a commit of another size and the node's box then moves (not with an
  explicit box, an instant motion, a pointer operation, or while the
  window is still opening).
- **The GPU rejecting a frame** with animations: the frame is tried again
  without them (`render::frame::render`, the first retry); if that one is
  accepted, the kinds drawn are switched off (`EffectPass::rejected`) until
  their source changes, and `Limen::effect_ready` reports it once.
- **Status file**: `<socket>.shaders` next to the socket, one line per
  kind (`open ok`, `close error MESSAGE`, `resize none`), rewritten when a
  status changes; the debug state's `effects` has the same text, the counts
  of animations, snapshots and layers, and how many were drawn.
- **Examples**: `examples/shaders/fade-scale.wgsl`, `glass-melt.wgsl`,
  `wipe.wgsl` (open and close) and `crossfade.wgsl` (resize), compiled by
  `render::effects::shader::tests::the_examples_compile`.

Left out of this pass, beyond "Not in this pass" above: per-window choice
by the window manager (no protocol change was needed for the rest), a
curve or duration per animation for resize (it follows the spring), and a
watcher on shader files (a changed file is read before the next animation
of its kind, not when it is saved).

Needs eyes on the real GPU (RTX 4060), not done here: the look of the
three examples, the cost of the full repaints and the two layers at the
monitor's resolution and refresh rate, a dmabuf client's snapshot (a
closing game or browser), and direct scan-out coming back after an
animation of a full-screen window.

## A look's effects: shaders at fixed hooks (0.3.0)

The three shaders above are the person's (`[motion.shaders]`). A look (or
a plugin granted `window_effects`) gives limen effects of its own, as data:
WGSL for fixed hooks, checked like the person's, never code that runs per
frame. limen-protocols' `effects` module holds the contract (the hooks,
the interface, the limits, the shipped effects) and its `check` feature
the checker, so `victi-look check`, the shell before it applies a look,
and limen when it loads one check a shader with the same code.

### The hooks

| Hook (`[effects]` key) | Drawn | Function | Deformation |
|---|---|---|---|
| `open` | a window from its first frame | `open_color` | `open_deform` |
| `close` | a window's last picture | `close_color` | `close_deform` |
| `resize` | the old and new picture | `resize_color` | |
| `minimize` | a window hidden as minimised, towards its taskbar entry (else the bottom middle) | `minimize_color` | `minimize_deform` |
| `restore` | a minimised window shown again, from there | `restore_color` | `restore_deform` |
| `to_workspace` | a window sent to a workspace not shown | `to_workspace_color` | `to_workspace_deform` |
| `focus` | the window taking the keyboard, a short highlight | `focus_color` | |
| `workspace` | an output's windows, outgoing and incoming | `workspace_color` | |
| `lock` | the lock's entrance over black | `lock_color` | |
| `unlock` | the lock's last picture over the session | `unlock_color` | |
| `move` | a window dragged, and settling after | `move_color` | `move_deform` |
| `post` | every window, all the time | `post_color` | |

`fn HOOK_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32>` reads
`window_picture(coords)` and `window_prev_picture(coords)` (premultiplied,
linear light, transparent outside); `anim` has `progress` (the curve's),
`progress_raw`, `time`, `seed`, `size`, `size_from`, `size_to`, `scale`,
`focused`, `window` and `output` (logical rectangles), `origin` (the
minimise target, the pointer of a drag), `direction` (a switch's or a move
to a workspace's), `params` (16 numbers of the look's, options of the look
among them) and `palette` (the look's roles: accent, fg, bg, surface,
edge, danger, warning, success, linear and premultiplied, for the scheme
in use). A deformation `fn HOOK_deform(grid: vec2<f32>, lag: vec2<f32>,
anim: WindowAnim) -> vec2<f32>` moves the points of a grid over the window
(`grid` 0 to 1, `lag` the spring's offset of that point for `move`; at most
32 by 32, the look's `grid`) to where they are drawn, in logical pixels of
the window; limen clamps them to the output's reach and draws a point that
is not a number where it would be at rest.

### Limits

The person's shaders' subset (no resources, no entry points, no names
starting `limen_`), and: at most 64 KiB, 16 picture reads per pixel
(counted statically, a read in a loop once per step), 64 steps a loop, 256
for nested loops together (calls included), 8192 expressions and
statements, an effect at most 1.5 s whatever its timing says. A shader
over these is refused when it is loaded, with its file and line, and its
hook draws limen's own.

### The plan

The shell writes what a look's effects resolve to, its paths absolute,
its numbers from the look's options, its palette, to
`$XDG_STATE_HOME/victi/effects/HASH.toml` (victi-config's `fx::Plan`) and
names it in limen.toml: `[motion] look_effects`. limen reads it with the
rest of limen.toml; metator reads it for the windows each hook applies to
(`windows` patterns, as window rules match). `[motion.effects] HOOK =
"builtin"` keeps limen's own for one hook whatever the look says
(Settings, Appearance, Look effects); `[motion] workspace = "look"` has
the look's `workspace` effect draw switches (a look with one sets it where
the person chose nothing). The person's `[motion.shaders]` come before the
look's for open, close and resize.

### How it runs

- **Off the main thread.** A shader is checked at once when the
  configuration is read; its pipeline (two with a deformation) is made on
  a thread of its own, and the event loop is woken when it is there. Until
  then the hook draws limen's own: nothing waits for a driver's first
  compile (tested with `LIMEN_EFFECT_COMPILE_DELAY_MS`, or
  `EffectShaders::compile_delay` in-process).
- **A GPU-time budget.** Every effect draw is timed with the material
  shaders' watchdog (6 ms by default, three frames in ten over it). An
  effect over it is switched off for the rest of the session, said once in
  the log and in the status file (`<socket>.shaders`, one line per hook),
  and its hook draws limen's own; a frame without it is drawn at once.
- **Reduced motion** (or `[motion] enabled = false`) draws no effect but
  the post-process, whose time then stands still.
- **The window manager** hears which hooks have an effect ready
  (`limen_window_manager_v1.effect_hooks`, after `enable_features` with
  `effect_hooks`), says which windows each hook applies to
  (`limen_window_v1.set_effect_hooks`), why a window is hidden or shown
  (`effect_transition`: minimised, restored, sent to a workspace) and asks
  for a switch drawn by limen (`switch_effect`, before it hides and shows
  the windows of the update). limen draws; metator only tells.
- **One effect per window per frame**, in this order: a switch, closing
  and leaving pictures, a drag, open and restore, resize, the post-process,
  a window shader of the window manager's. While the screen is locked only
  the lock's entrance is drawn, over the lock alone.
- **At rest nothing is drawn**, but by an animated post-process (`animated
  = true`, only for `post`), which keeps frames coming while a window it
  draws is shown.

### Shipped effects

`builtin:NAME` in a look's `[effects]`: `scale-fade-open` and
`scale-fade-close` (`params[0].x` the scale it starts or ends at),
`dissolve-close` (grains, an accent edge), `genie-minimize` and
`genie-restore` (the window drawn into its target along a curve),
`glide` and `push` (workspace: the outgoing picture slides or is pushed
back as the incoming one slides in) and `wobbly` (`move`: the grid follows
the pointer on springs, `stiffness` and `damping`). Without a look's
effects, every hook draws exactly what limen drew before.

### Not provable on lavapipe

`tools/effects-on-gpu.sh` runs what needs a real card and says what to look
at: the GPU-time budget against real frame times at the monitor's refresh
rate, the first compile on a driver with a cold shader cache, the
deformations' smoothness and tearing at 120 Hz and more, a dmabuf client's
closing picture through an effect, direct scan-out coming back after an
effect over a full-screen window, and a device lost while a pipeline is
being made.
