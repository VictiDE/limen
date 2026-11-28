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

```
limen/
  Cargo.toml
  src/
    main.rs            arguments, backend choice, start-up order
    state.rs           the one state struct the event loop owns
    config.rs          reads its part of the settings, applies changes live
    backend/
      drm.rs           real session: connectors, modes, page flips, VRR
      nested.rs        a window inside another compositor (development)
      headless.rs      paints into memory (tests)
    render/
      device.rs        wgpu instance, adapter, device; device-loss recovery
      import.rs        client buffers: dmabuf (planes, modifiers), shm
      damage.rs        which areas changed since the last frame
      frame.rs         builds and submits one frame for one output
      color.rs         colour spaces of surfaces and outputs, linear blending
      capture.rs       frames for the portal and for screencopy
      passes/
        compose.rs     surfaces into the linear working image
        backdrop.rs    the blurred copy of what is behind, shared per frame
        material.rs    glass: refraction, frost, tint, rim, by region
        present.rs     working image to the output's format
      shaders/         WGSL
    scene/
      node.rs          a surface or group with animated properties
      tree.rs          stacking order per output
      transaction.rs   changes that apply together with one frame
    motion/
      spring.rs        critically damped springs with velocity
      target.rs        targets set by the WM, interruption mid-way
      direct.rs        positions set directly during drags and gestures
    protocol/
      xdg.rs  layer.rs  lock.rs  background_effect.rs  screencopy.rs ...
      wm.rs            limen_window_management_v1
      materials.rs     limen_materials_v1
      capture.rs       limen_capture_v1
    input/
      seat.rs  keyboard.rs  pointer.rs  gesture.rs  tablet.rs  ime.rs
    output/
      mode.rs  scale.rs  color.rs
  tests/
    scenarios/         scripted runs against the headless backend
    references/        reference pictures, per renderer
  tools/
    stub-client/       a minimal client that shows coloured windows on command
```

## How one frame is made

1. Clients commit buffers; the WM commits a batch of changes. Both land in a pending transaction.
2. When an output is due a frame, the transaction is applied to the scene.
3. `motion` advances every animated property by the frame time.
4. `damage` works out what changed. If nothing did, no frame is painted.
5. Passes run: compose, then the backdrop blur (once per output, only if some material needs it), then materials, then present.
6. The frame is handed to the backend. Frame callbacks and presentation feedback go out when it is shown.

The WM is never waited for inside this loop.

## Materials

A material region is a shape with parameters. The compositor draws it under the surface that declared it, reading the shared backdrop image. A region costs one draw; the blur is paid once per output per frame, however many regions there are. In high-contrast mode the material pass draws opaque fills instead.

`ext-background-effect` is mapped onto the same pass with default parameters.

## The session lock

While a lock is held, the scene for every output contains only lock surfaces. If the lock client disconnects without unlocking, the outputs stay blank and locked. This rule lives in `scene`, not in the protocol handler, so no other code path can show a window.

## Output to DRM with wgpu

wgpu's swapchain targets a window system, not DRM. The planned path: allocate the output images ourselves (GBM or Vulkan images exported as dmabuf), wrap them as wgpu textures through wgpu-hal, render into them, and give them to KMS as framebuffers. This is the main technical unknown and the first thing the first milestone tests on NVIDIA.

## Tests

- Scenario tests start `limen` headless with the stub client and, when needed, `metator`. They check geometry through the protocols and pictures against references with a tolerance.
- Lock scenarios: the lock client dying, an output removed while locked.
- Hardware-only checks (direct scanout, VRR, sleep, hot-plug) are run by hand on a test machine.

## First milestone

DRM backend on NVIDIA, shm and dmabuf import, the compose and present passes, one output, keyboard and pointer, `xdg-shell`, `layer-shell`, a minimal `limen_window_management_v1`, one material (blur with rounding and tint), the headless backend and one scenario test.

## Open

- One thread, or a render thread per output.
- Whether to implement smithay's renderer traits on top of the wgpu renderer to reuse its helpers, or stay fully separate.
- The exact path for wgpu output to DRM (GBM-allocated or Vulkan-allocated images).
- Direct scanout and explicit sync: in which milestone.
