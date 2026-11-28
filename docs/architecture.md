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
        backdrop.rs    the blurred copy of what is behind, shared per frame
        material.rs    glass: refraction, frost, tint, rim, by region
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
      layer.rs  lock.rs  background_effect.rs  screencopy.rs ...
      wm.rs            limen_window_management_v1
      materials.rs     limen_materials_v1
      capture.rs       limen_capture_v1
    input/
  ·   seat.rs          wl_seat with keyboard and pointer objects, no devices yet
      keyboard.rs  pointer.rs  gesture.rs  tablet.rs  ime.rs
    output/
      mode.rs  scale.rs  color.rs
  tests/
  · scenarios/         scripted runs against the headless backend (one test target)
  · references/        reference pictures
  tools/
  · stub-client/       a minimal client that shows coloured windows (a binary of this package)
```

## How one frame is made

1. Clients commit buffers; the WM commits a batch of changes. Both land in a pending transaction.
2. When an output is due a frame, the transaction is applied to the scene. Frames are on demand: a change asks the backend for a frame, and the backend says when the output is due one (headless: a timer at the next refresh slot; DRM: after the previous page flip).
3. `motion` advances every animated property by the frame time.
4. `damage` works out what changed. If nothing did, no frame is painted.
5. Passes run: compose, then the backdrop blur (once per output, only if some material needs it), then materials, then present.
6. The frame is handed to the backend. Frame callbacks and presentation feedback go out when it is shown.

The WM is never waited for inside this loop.

Today steps 1, 2, 4, 5 (compose, present) and 6 exist: there is no transaction and no motion yet, and damage is all or nothing. Client pixels are taken as sRGB-encoded with premultiplied alpha, decoded to linear light in the compose shader and blended in `Rgba16Float`.

## Materials

A material region is a shape with parameters. The compositor draws it under the surface that declared it, reading the shared backdrop image. A region costs one draw; the blur is paid once per output per frame, however many regions there are. In high-contrast mode the material pass draws opaque fills instead.

`ext-background-effect` is mapped onto the same pass with default parameters.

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
