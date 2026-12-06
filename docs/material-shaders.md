# Material shaders (`limen_materials_v1` versions 5 and 6)

A client's WGSL function drawn in a region instead of the built-in
glass. The protocol, the shader's interface and the trust rule are
limen-protocols' `docs/material-shaders.md`; this page is limen's side:
where the code is, what it checks, what it costs, and what is not done.

## Code

| Where | What |
|---|---|
| `render/effects/shader.rs` | The animation shaders' machinery, shared: parsing the user's code with limen's declarations after it (`parse_user`, lines and columns the user's), refusing entry points, resources, overrides and `limen_` names (`refuse_foreign`), validating the whole module (`validate`) |
| `render/effects/material.rs` | A material shader: the signature, the static limits on naga's IR (`Analysis`: counted loops, nested steps, backdrop reads), and the wrapped module: the client's code, the interface, the built-in glass's WGSL (`shaders/material.wgsl`, whose names all start with `limen_`) and the prelude (`backdrop`, `backdrop_blur`, the fragment entry point `limen_fs_material`) |
| `render/passes/material.rs` | `CustomDraw` on a `GlassRegion` (the program, its parameters, time and pointer when read), `GlassContext` (what building glass needs: the usable programs, the frame's time and pointer, reduced motion), the pipelines (`MaterialPass::set_program`, one per shader, layout: the glass's bind group and a second with the region's `CustomUniform` at a dynamic offset), the draw (a render pass per client region, timed), the watchdog (`Watch`) |
| `protocol/materials.rs` | `create_shader` (trust, limits, reading the fd, checking, the pipeline, `ready`/`failed`), the region's `set_shader`/`set_parameter`/`set_parameter_colour`, `ShaderRecord`s by client, switching a shader off, what each output showed (`ShaderShown`), device loss |
| `state.rs` | The frame's `MaterialFrame` (time, pointer, reduced motion) before an output renders; after it, `material_frame_done` (what was shown, the watchdog's verdicts) and frames kept coming while an animated shader was drawn |
| `protocol/clients.rs` | A pointer motion asks for a frame while a shader that reads it is on an output |
| `gpu_loss.rs` | Pipelines made again on a new device; a shader drawn in the last frame before a second loss switched off |
| `window_effects.rs` | The status file (`<socket>.shaders`) gets a line `material error MESSAGE` for the latest material shader that was refused or switched off; victi-settings shows every `error` line already |
| `examples/materials/` | `glass.wgsl` (the built-in glass as a shader), `ripple.wgsl` (a liquid ripple following the pointer, animated), `halftone.wgsl` (halftone and pixelated backdrop), `grain.wgsl` (grainy frost); compiled by `render::effects::material::tests::the_examples_compile` |

## A shader's own outline, and 128 parameters

From what the Vitreus shell draws
(a bar of 44 melted boxes and ellipses, lobed drops, rims that
bulge), a shader may declare `fn material_outline(p: vec2<f32>) -> f32`.
The region's rounded rectangle is then only its box, and the pipeline's
fragment entry is `limen_fs_material_outline`: it evaluates the outline
once at the pixel, takes its gradient from the pixel's neighbours
(`dpdx`/`dpdy`, before any branch), antialiases the edge over half a pixel
of that gradient (right also for a distance that is not exact, such as a
smooth union), cuts it to the box, and hands the shader that distance and
normal. The outline's loops are held to the same limits and it may not read
the backdrop. Its data comes in the parameters, of which a region now has
128 (`material_param(i)`; the first eight are `m.params`), as one uniform
slot of 2304 bytes per shader region and frame.


A region with a usable shader is planned as any glass region (it takes
its place in drawing order, under its surface, after the capture its
surface's glass reads), with two differences: its capture covers its
bounds grown by `CUSTOM_REACH` (32 logical px) and the blur ladder from
the sharp copy up to its `set_blur` σ, so whatever `backdrop` and
`backdrop_blur` read is in the capture; and it is drawn in a render pass
of its own with its program's pipeline. The vertex stage, the outline
(rounded rectangle or a group's smooth union), the clip and the coverage
are the built-in glass's own functions, so a shader's region is cut,
faded and antialiased exactly as built-in glass is. Reads beyond the
reach are clamped to it; σ beyond `set_blur` is clamped to it.

Damage: the region's description includes its shader and parameters,
its time only for an animated shader and its pointer only for one that
reads it, so the tracker repaints it exactly when one of them changes,
and when what is behind it changes (as for built-in glass).

Frames: an output's frame records which shaders it drew
(`CustomShown`); when one is animated and the clock is real, the next
frame is asked for at once, as for motion. A shader that is not drawn (off
every output, covered by an opaque surface, its output off, behind the
lock) asks for nothing: the frames stop. With the manual clock (tests) a
step of the clock asks for the frame.

## Checks and limits

| Check | Where | Answer |
|---|---|---|
| material shaders forbidden in the settings (`limen.toml` `[render] material_shaders = false`; default allowed; live). Clients that connect while they are forbidden are shown `limen_material_manager_v1` at version 4, which has no `create_shader`, so a client that looks at the version falls back by itself (two globals; each client sees the one that matched the setting when it connected, for its whole life, `ManagerGlobal::can_view`); turning it off also stops every shader in use | `create_material_shader`, `set_material_shaders` | `failed` ("material shaders are turned off ..."), its regions built-in glass |
| sandboxed client (`security::may_see(client, "limen_material_shader_v1")`: a security context, or a test's withheld name) | `create_material_shader` | `failed`, its regions built-in glass |
| more than 16 live shader objects of one client (failed ones count while they live) | same | `failed` |
| the source not a regular file or memfd (a pipe could keep limen waiting), shorter than `size`, larger than 64 KiB, not UTF-8 | `read_source` | `failed` |
| a source switched off earlier this session | same | `failed` with the same message, no new report |
| entry points, resources, overrides, `limen_` names; the signature; naga's validation of the whole module | `effects::material::wrap` | `failed` with line and column |
| loops: only `for` loops counted to at most 64 steps, 256 nested (helpers included); `loop`, `while` refused | `Analysis::loop_steps` | `failed` |
| `backdrop`/`backdrop_blur` calls, at most 16 per invocation counted statically | `Analysis::block` | `failed` |
| the pipeline, inside an error scope | `MaterialPass::set_program` | `failed` ("the GPU refused it") |
| the GPU time of a shader's passes in a frame over the budget (6 ms; `Options::material_budget`) in 3 of its last 10 frames | `Watch::collect` | switched off: `failed`, built-in glass, one report |
| a second device loss while frames drew it (the first is forgiven: a reset or a suspend loses the device too) | `material_shaders_device_replaced` | switched off |
| a new device refusing it | same | switched off |

Recursion never gets as far as the analysis: naga's WGSL front end
refuses a function that calls itself, directly or through others
(`recursion_is_refused`).

The budget is `--material-budget MS` on the command line
(`Options::material_budget`): tests and the end-to-end checks on lavapipe
give it a second or two, since a software renderer on a busy host is over 6
ms with any shader of some size. On lavapipe at 6 ms the liquid bar above is
switched off (correctly: that device cannot afford it) and scaena draws it
with blur strips again.

**Not caught statically**: arithmetic (a straight-line function of 64 KiB,
transcendentals in every step of 256), a region covering a 4K screen, the
cache cost of scattered reads within the reach, a driver that compiles or
runs a module slowly. The watchdog catches those after three slow frames;
a single frame that never ends is the GPU's to cut (a reset is device
loss, which limen survives; a shader drawn in the last frame before two
losses is switched off).
Without `TIMESTAMP_QUERY` (it is on the RTX 4060 and on lavapipe) there is
no watchdog: `Watch::available` is false and nothing is measured.

## Cost (lavapipe, the build host, a busy 12-core CPU)

From the tests (`tests/materials/shaders.rs`, `the_watchdog_…`, the
watchdog's own GPU timestamps):

| Shader | Region | GPU time of its pass |
|---|---|---|
| invert (one `backdrop` read) | 200 × 200 | 0.17 to 0.23 ms (1.1 ms the first frame) |
| a deliberately heavy one: 16 × 16 nested steps of five transcendentals | 700 × 350 | 36 to 90 ms |
| scaena's glass over its own outline: Vitreus's liquid bar, 36 melted boxes and ellipses (`scaena/tests/limen/liquid-bar.plm`), the pointer moving | 1000 × 210 box | 11.5 ms on average, 27 ms the most (41 frames, load average 21 to 28); 7.5 to 135 ms in runs at the default budget, which switched it off after three frames |

At rest a shader that is not animated costs nothing: no frame and 2
wake-ups of limen's loop in 10 s (`perf`, `material_shaders_rest_…`, the
same as without it); an animated one draws a frame each refresh while it
is on screen (60 a second on the headless output) and none once it is
moved off every output.

Building a shader (`create_shader`, on limen's thread, before it answers):
parsing and validating the client's code and the whole module with naga,
then the pipeline. The glass's WGSL is in every module, so a shader of a
few lines costs what validating `material.wgsl` costs; a client making
shaders in a loop is bounded by the 16 live objects.

## Version 6: paced shaders, `material_time()`, 256 parameters

- **Paced** (`create_shader` with `animated` and `paced`; `render::effects::material::pace` reads `const MATERIAL_FPS: f32 = N;`, 1 to 30, from naga's IR; anything else is `failed`, never a protocol error): `ProgramInfo::fps`; the time the region's uniform gets is `ProgramInfo::time_at` (the backend's clock since the shader was made, rounded down to a multiple of 1/N). After every frame of an output that presents, `MaterialsState::next_pace_step` says when the time of a paced shader that frame drew next moves; `State::pace_frames_in` arms one calloop timer for the earliest (`wakes` counts it as `material-pace`, `armed.material_pace`), whose firing marks the scene changed. The frame then draws the next step; damage tracking compares the region's `CustomDraw` (time included), so only a region whose step moved is drawn again. Nothing is armed while no output's last frame drew a paced shader: off every output, covered by an opaque window (not drawn), an output powered off (no frame), the session locked (only the lock is drawn), or with reduced motion (the time stands at 0). An unpaced animated shader keeps making a frame each refresh, and then the pace timer has nothing to do. Captures do not drive frames: a capture waiting for damage gets the next step's frame when it comes.
- **One clock**: every shader's time is the backend's (`backend.now()`), as the window shaders' (`window_effects`) is; a paced and an animated shader drawn in one frame read the same moment, the paced one rounded down.
- **`material_time()`**: `limen_custom.values.x`, callable from `material` and `material_outline`; 0 unless `animated`, as `m.time` is.
- **256 parameters** a region of version 6 (`MaterialRegion::version`, from `get_region`; `set_parameter` past `parameters(version) − 1` is `invalid_parameter`); the uniform slot is 4160 bytes (4352 aligned) for every region, of either version.
- **No pane for an outline not used**: a shader with its own outline that failed, was switched off by the watchdog, or by `[render] material_shaders = false`, is in `MaterialPass::dark`; a region of version 6 using it is left out of the frame (its box is not its shape). A region of version 5 draws the built-in glass in its box, as before. A destroyed shader leaves `dark`.
- `[render] material_shaders = false`: the manager global is offered at version 4, without shaders, as before.

Measured (lavapipe, debug build, the host at load 30 to 45; tests in the round):

| | |
|---|---|
| paced at 20 a second, shown (`perf`, `a_paced_shader_wakes_limen_at_its_pace_and_only_while_shown`, 3 s) | 60 pace wake-ups, 60 frames |
| off every output, covered, its output off, locked (2 s each) | 0 wake-ups, 0 frames (at most one frame when locking) |
| beside an animated shader (2 s) | 0 pace wake-ups, 120 frames (the animated one's) |
| an output capture asking frame after frame, paced at 5 (`capture`, 2 s) | 11 frames captured, 11 pace wake-ups |

## Needs the real GPU (RTX 4060), not done here

- The look of the four examples, and of the ripple following the pointer
  at 240 Hz.
- What the passes cost there, and whether 6 ms is the right budget (an
  RTX 4060 runs the heavy test shader in a fraction of a millisecond; a
  4K output with a full-screen region is the case to measure).
- NVIDIA's timestamps around a render pass, and a deliberately endless
  shader (a loop the analysis cannot see, such as a huge straight-line
  function) to see the watchdog and, past it, the device-loss path.
- Direct scan-out next to a shader region. The rule is the built-in
  glass's: only a surface with nothing drawn over it is scanned out, and
  its own regions lie under its opaque buffer, hidden; a shader region on
  a surface above it composes the frame.
