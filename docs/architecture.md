# limen architecture

## Role

`limen` owns the screen, the input devices and every client connection. It decides nothing about window policy and draws no interface. Three things are its job:

- show client surfaces, composed into frames;
- move surfaces to the targets the window manager sets;
- draw materials (glass, blur, refraction) under surfaces that ask for them.

## What it is built on

| Need | Source |
|---|---|
| Wayland protocol plumbing, seats, data devices | smithay (`wayland_frontend`, `desktop`) |
| DRM/KMS, GBM, udev, libseat, libinput | smithay backends |
| Rendering | own code on wgpu (Vulkan); smithay's renderers are not used |
| Event loop | calloop |
| `limen_*` protocol bindings | `limen-protocols` (server side) |
| Settings | `victi-config` |

## Layout

Files marked `·` exist; the others are planned.

```
limen/
  Cargo.toml           one package: the limen library and binary, and the stub-client binary
  src/
  · main.rs            arguments, backend choice
  · lib.rs             start-up order and the run loop; a library so tests run limen in-process
  · state.rs           the one state struct the event loop owns; the window-policy hook
    config.rs          reads its part of the settings, applies changes live
    backend/
  · mod.rs             the backend enum: output, frame scheduling, frame targets
      drm.rs           real session: connectors, modes, page flips, VRR
      nested.rs        a window inside another compositor (development)
  · headless.rs        paints into an offscreen texture (tests)
    render/
  · device.rs          wgpu instance, adapter, device; device-loss recovery (later)
  · import.rs          client buffers: shm now, dmabuf (planes, modifiers) later
  · damage.rs          what changed since the last frame (all or nothing for now)
  · frame.rs           builds and submits one frame for one output
  · color.rs           transfer functions; linear blending
  · capture.rs         reading frames back; frames for the portal and screencopy later
      passes/
  ·     compose.rs     surfaces into the linear working image
  ·     backdrop.rs    the blurred copy of what is behind (a Gaussian ladder), per capture
  ·     material.rs    glass by region (refraction, blur, frost, tint, rim); the frame plan
  ·     present.rs     working image to the output's format
  · shaders/           WGSL
    scene/
  · node.rs            a toplevel node; later any surface or group with animated properties
  · tree.rs            stacking order, surface positions (subsurfaces, popups, offsets)
  · placement.rs       TEMPORARY column placement until the WM protocol exists
      transaction.rs   changes that apply together with one frame
    motion/
      spring.rs        critically damped springs with velocity
      target.rs        targets set by the WM, interruption mid-way
      direct.rs        positions set directly during drags and gestures
    protocol/
  · compositor.rs      wl_compositor, wl_subcompositor, wl_shm
  · xdg.rs             xdg-shell, xdg-decoration (always server-side)
  · output.rs          wl_output, xdg-output, wp_presentation
      layer.rs  lock.rs  screencopy.rs ...
      wm.rs            limen_window_management_v1
  ·   materials.rs     limen_materials_v1 and ext-background-effect-v1
      capture.rs       limen_capture_v1
    input/
  ·   seat.rs          wl_seat with keyboard and pointer objects, no devices yet
      keyboard.rs  pointer.rs  gesture.rs  tablet.rs  ime.rs
    output/
      mode.rs  scale.rs  color.rs
  tests/
  · scenarios/         scripted runs against the headless backend (one test target)
  · materials/         the materials protocol and the glass: protocol, pictures, showcase, bench
  · references/        reference pictures
  tools/
  · stub-client/       a minimal client that shows coloured windows (a binary of this package)
```

## How one frame is made

1. Clients commit buffers; the WM commits a batch of changes. Both land in a pending transaction.
2. When an output is due a frame, the transaction is applied to the scene. Frames are on demand: a change asks the backend for a frame, and the backend says when the output is due one (headless: a timer at the next refresh slot; DRM: after the previous page flip).
3. `motion` advances every animated property by the frame time.
4. `damage` works out what changed. If nothing did, no frame is painted.
5. Passes run: compose, with the backdrop capture and the material pass between the surfaces that have glass (see Materials), then present.
6. The frame is handed to the backend. Frame callbacks and presentation feedback go out when it is shown.

The WM is never waited for inside this loop.

Today steps 1, 2, 4, 5 and 6 exist: there is no transaction and no motion yet, and damage is all or nothing. Client pixels are taken as sRGB-encoded with premultiplied alpha, decoded to linear light in the compose shader and blended in `Rgba16Float`.

## Materials

A material region is a rounded rectangle (per-corner radii) in surface-local logical pixels with a material: blur (a Gaussian σ), refraction (depth and band width), frost, tint and rim light. Clients declare regions through `limen_materials_v1`; third-party programs get the same glass through `ext-background-effect-v1`. The compositor draws each region under the surface that declared it, in the same frame.

### Protocol state

`protocol/materials.rs` keeps a surface's regions in smithay's cached surface state (`SurfaceMaterials`, a `Cacheable`): every region request changes the pending list, and `wl_surface.commit` makes it current, so a synchronized subsurface's regions apply with its parent's commit like its buffer. The renderer reads only the current list. A live `limen_surface_materials_v1` is recorded in the surface's data map (the `already_exists` check); region objects hold their parent materials object and become inert when it or the surface is destroyed, and the state goes away with the surface.

High contrast is `Options::high_contrast` (`--high-contrast`); `Limen::set_high_contrast` switches it live, sends `contrast` to every bound manager and withdraws the blur capability of `ext-background-effect` (whose regions then draw nothing). The settings code calls it when the setting changes.

`ext-background-effect-v1` comes from `wayland-protocols` (the `staging` feature, which smithay 0.7 already enables). Its blur region (a `wl_region`, double-buffered the same way) is cut into non-overlapping rectangles, each drawn as a square-cornered region with σ = 14 logical pixels and nothing else.

### The backdrop: a Gaussian ladder

`render/passes/backdrop.rs`. A *capture* copies the working image (everything composed so far, linear light, `Rgba16Float`) into a sharp base and builds a ladder of blurred images: step `k` is the base blurred by a Gaussian of σ = √2^k output pixels (1.41, 2, 2.83, ... 128), half an octave apart. The steps live in two mip chains (chain A: σ = 1.41·2^j at mip j; chain B: σ = 2·2^j), so each step is stored at a resolution where its σ is 1.3–1.9 texels. Each step is made from the one below by a separable Gaussian with the variance difference (Gaussians compose by adding variances), and going down an octave is folded into the passes. The kernels are exact sampled Gaussians, applied as bilinear pairs.

Why this and not dual Kawase: Kawase is cheaper but has no σ; its strength comes in iteration counts with an empirical mapping and its kernel is not Gaussian. The ladder gives a Gaussian of the requested σ for every region:

- a region's σ falls between two steps; the material pass reads both and mixes them with the weight that gives exactly the requested variance. Two Gaussians half an octave apart mix into a kernel within 5% (of its peak) of the true Gaussian, and within 0.03 (absolute) of its frequency response everywhere; on a step it is exact;
- levels are read with a cubic B-spline (four bilinear fetches). The stored σ is lowered by the B-spline's own variance (1/3 texel²), so what a region sees has exactly the step's σ, smoothly (C²) interpolated: no blockiness when a coarse level is magnified;
- every stored level is band-limited (response below 3·10⁻⁴ at its Nyquist frequency), so a coarse level does not alias: content moving under the glass by a pixel moves the blur by a pixel, without shimmering (a test checks this on the coarse levels);
- everything is in linear light: bright areas bloom as they should and dark edges get no halos. Past the edge of the output the content is mirrored.

A capture computes only what its regions read: chain A down to the highest step, the B levels that are sampled, and when nothing reads the full-resolution steps (any blur from 2.83 px up) the first octave straight from the base. It runs inside a scissor rectangle: the union of the areas its regions sample, grown by the reach of every pass. The textures are padded to a multiple of 64 pixels, so every mip is exactly half the one above.

### The material pass

`render/passes/material.rs` and `shaders/material.wgsl` draw one instance per region, over its bounds clipped to the surface:

- shape: signed distance to the rounded rectangle (per-corner radii, clamped CSS-style so adjacent radii fit their side); the coverage `clamp(0.5 − d, 0, 1)` antialiases the edge;
- refraction: within the band the glass is a circular bevel whose tilt grows from 0 at the band's inner side to θ_max at the edge. A vertical view ray bends by Snell's law (index 1.5) and reaches the backdrop further inside, displaced in proportion to tan(θ − asin(sin θ / n)), normalized to `depth` at the edge. θ_max is chosen per region so that the displacement never grows faster than 0.8 px per pixel: the edge magnifies what is behind it, strongly, like a thick glass edge, but never folds it into a mirrored copy (a vertical bevel always would). The direction is the gradient of a distance field whose corner radii are at least the band width, so it is continuous around corners and there are no seams; the band is limited to half the region's smaller side. Red and blue use indices 1.485 and 1.52 (a faint dispersion fringe). If a client asks for a depth the band cannot take without folding, the blur is widened where the backdrop is squeezed, so the edge does not alias;
- blur: the two ladder steps around the region's σ (see above);
- frost: more blur (σ grows by 14 logical px at frost 1) and a share of the light (up to 45%) scattered into a wide halo (σ at least 28 logical px). No noise: frosted glass here is diffusion only;
- tint: `mix(backdrop, tint, alpha × amount)` in linear light;
- rim light: a highlight along the inside of the edge over the rim width, falling off quadratically, brighter where the edge faces the light (from above, slightly left) and a little on the opposite edge;
- dither: static triangular noise per output pixel, under one step of the output's 8-bit sRGB encoding at the colour's own level, only inside glass, so smooth dark gradients do not band.

In high contrast a region is an opaque fill in its tint colour (dark grey, sRGB 0x20, without a tint), drawn by a pipeline that has no backdrop bound; no capture is taken.

### Where glass goes in a frame, and glass on glass

`material::plan_layers` turns the stacking order into steps: compose the surfaces below the first surface with glass, capture, draw its regions, compose up to the next surface with glass, and so on. Every region sees exactly what is drawn before its surface, including lower glass. The rule for captures:

1. the first capture is taken right below the lowest surface with glass;
2. a higher surface with glass reuses the latest capture when nothing drawn since that capture (surfaces and glass) overlaps the area its regions depend on (the regions grown by the refraction depth and 3.5 σ). The capture is then exactly what is behind the surface, so the reuse is free and exact: glass windows side by side cost one capture;
3. otherwise a new capture is taken right below that surface, limited to the area its regions sample: a glass popup over a glass window costs a small second capture, and sees the window and its glass;
4. after 4 captures in one frame, further surfaces reuse the latest one. That is the one inexact case: such glass does not see what was drawn between that capture and its surface.

Regions of one surface share one capture and do not see each other, as the protocol says. Regions follow the surface's mapping onto the output, so they move and scale with it. Each region carries an opacity that multiplies its coverage; it is 1 until nodes fade, and then takes the node's opacity.

### Damage

Damage is all or nothing today; each drawn surface's description includes its glass regions, so a material change repaints, unchanged glass does not, and anything moving under glass repaints it. With per-region damage, a region becomes dirty when anything changes inside its dependency area (rule 2 above), not only inside its bounds.

### Costs

Measured on the RTX 4060 (driver 620.73.04) at 1920x1080, release build, wall time per frame with the GPU waited for (`tests/materials/bench.rs`):

| Scene | ms per frame | CPU encoding |
|---|---|---|
| a full-screen window, no glass | 0.11 | 0.02 |
| plus a glass bar (σ 22, full width, 46 px) | 0.29 | 0.09 |
| plus 9 regions on 2 surfaces (blur, refraction, frost, glass on glass; 2 captures, 26 blur passes) | 0.94 | 0.20 |
| the same in high contrast | 0.21 | 0.07 |

The ladder textures take about 4.7 times the size of the working image per output (78 MB at 1920x1080); they are made on the first capture.

## The session lock

While a lock is held, the scene for every output contains only lock surfaces. If the lock client disconnects without unlocking, the outputs stay blank and locked. This rule lives in `scene`, not in the protocol handler, so no other code path can show a window.

## Output to DRM with wgpu

wgpu's swapchain targets a window system, not DRM. The planned path: allocate the output images ourselves, wrap them as wgpu textures through wgpu-hal, render into them, and give them to KMS as framebuffers. This is the main technical unknown and the first thing the first milestone tests on NVIDIA.

What wgpu 30 offers for it (read from the wgpu-hal source):

- Device: create it with `hal::vulkan::Adapter::open_with_callback` (extra device extensions, e.g. `VK_KHR_external_semaphore_fd`) and `wgpu::Adapter::create_device_from_hal`; pick the physical device whose `VK_EXT_physical_device_drm` node matches the KMS device.
- GBM-allocated images: `gbm_bo_create_with_modifiers2` with the plane's `IN_FORMATS` modifiers, then `hal::vulkan::Device::texture_from_dmabuf_fd` (needs `Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF`; single memory plane only) and `wgpu::Device::create_texture_from_hal`.
- Vulkan-allocated images: create the `VkImage` ourselves (`DRM_FORMAT_MODIFIER_EXT` tiling with a modifier list, exportable dmabuf memory), export with `vkGetMemoryFdKHR`, read the modifier and plane layout back, wrap with `hal::vulkan::Device::texture_from_raw`. No GBM needed.
- Sync: a CPU wait on the submission before the atomic commit works first; the proper path is a binary semaphore exported as a sync file (`hal::vulkan::Queue::add_signal_semaphore`, `vkGetSemaphoreFdKHR`) used as the plane's `IN_FENCE_FD`.
- wgpu's own `drm` feature (`SurfaceTargetUnsafe::Drm`, `VK_EXT_acquire_drm_display`) presents through Vulkan's display swapchain. It hands the CRTC to the driver (no atomic commits of our own, no VRR control, no direct scanout), so it is only a quick experiment, not the path.

## Tests

- Scenario tests run `limen` headless inside the test process (each with its own runtime directory and socket under `/tmp/victi-test-limen-*`, so they run in parallel) and start the stub client, and later `metator`, as child processes. They check geometry from the scene (later through the protocols) and pictures against references with a tolerance. Pictures go to `target/scenarios/`.
- Rendering uses a software Vulkan adapter (lavapipe) by default; `LIMEN_TEST_GPU=hardware` runs on the GPU. `LIMEN_UPDATE_REFERENCES=1` rewrites `tests/references/`.
- The `materials` test target drives `limen_materials_v1` and `ext-background-effect-v1` from a client inside the test (requests, then the compositor's loop, then a `wl_display.sync`), and checks the glass over a test backdrop of black and white stripes and colour blocks: blur in linear light and close to the requested Gaussian, untouched pixels outside, rounded corners, tint, refraction near the edge only, high contrast without a capture, glass following what moves behind it, and no frame for an unchanged scene. Showcase pictures for people go to `target/showcase/`; the ignored `bench` test measures frame cost.
- One test drives the `limen` binary itself (arguments, SIGTERM, the screenshot on exit).
- Lock scenarios: the lock client dying, an output removed while locked.
- Hardware-only checks (direct scanout, VRR, sleep, hot-plug) are run by hand on a test machine.

## First milestone

DRM backend on NVIDIA, shm and dmabuf import, the compose and present passes, one output, keyboard and pointer, `xdg-shell`, `layer-shell`, a minimal `limen_window_management_v1`, one material (blur with rounding and tint), the headless backend and one scenario test.

## Open

- One thread, or a render thread per output.
- Whether to implement smithay's renderer traits on top of the wgpu renderer to reuse its helpers, or stay fully separate. For now separate: the protocol side already gets what it needs without them (`on_commit_buffer_handler` keeps buffers, damage and the surface view; `desktop::Window` and `PopupManager` give geometry, popups, frame callbacks and presentation feedback). The traits would buy smithay's damage tracker and element rendering, which assume one texture per surface drawn straight to the output, not a linear working image with passes and materials. Revisit if direct scanout or screencopy helpers turn out to need them.
- The exact path for wgpu output to DRM (GBM-allocated or Vulkan-allocated images).
- Direct scanout and explicit sync: in which milestone.
