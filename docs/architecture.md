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
  · debug.rs           the debug socket (--debug-socket): scene as JSON, screenshots, input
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
  · node.rs            windows, shell surfaces, layer surfaces; a node's animated properties
  · tree.rs            stacking order, what one frame draws where, hit testing
  · transaction.rs     window-manager changes that apply together with one frame
  · placement.rs       fallback column placement (--fallback-placement)
    motion/
  · spring.rs          damped springs of unit mass, solved exactly, with velocity
  · timed.rs           duration along a CSS cubic Bézier
  · target.rs          a value, its target and the motion under way; direct mode
    protocol/
  · compositor.rs      wl_compositor, wl_subcompositor, wl_shm
  · xdg.rs             xdg-shell, xdg-decoration (mode chosen by the WM)
  · output.rs          wl_output, xdg-output, wp_presentation
  · layer.rs           wlr-layer-shell
  · wm.rs, wm/         limen_window_management_v1
      lock.rs  background_effect.rs  screencopy.rs ...
      materials.rs     limen_materials_v1
      capture.rs       limen_capture_v1
    input/
  · mod.rs             events from the backend, keyboard focus, the input hold
  · seat.rs            wl_seat with keyboard and pointer
  · keyboard.rs        key bindings (xkbcommon) before delivery
  · pointer.rs         pointer focus, pointer bindings, pointer operations
      gesture.rs  tablet.rs  ime.rs
    output/
      mode.rs  scale.rs  color.rs
  tests/
  · scenarios/         scripted runs against the headless backend (one test target)
  · support/           an in-test window manager on limen-protocols (client side)
  · references/        reference pictures
  tools/
  · stub-client/       a minimal client that shows coloured windows (a binary of this package)
```

## How one frame is made

1. Clients commit buffers; the WM sends the requests of an update. Commits apply to the scene when smithay applies them (unless held, below); the WM's requests collect in a `Transaction` and apply all at once at `update_finish`, between two frames.
2. Frames are on demand: a change asks the backend for a frame, and the backend says when the output is due one (headless: a timer at the next refresh slot; DRM: after the previous page flip).
3. `motion` advances every animated property to the frame time. While anything moves, the next frame is asked for; once everything has settled, frames stop.
4. `damage` works out what changed. If nothing did, no frame is painted.
5. Passes run: compose, then the backdrop blur (once per output, only if some material needs it), then materials, then present.
6. The frame is handed to the backend. Frame callbacks and presentation feedback go out when it is shown.

The WM is never waited for inside this loop.

Today the backdrop and material passes do not exist and damage is all or nothing. Client pixels are taken as sRGB-encoded with premultiplied alpha, decoded to linear light in the compose shader and blended in `Rgba16Float`. Each surface is one quad: its rectangle on screen (node position, box fitting, scale), its opacity (the node's, multiplied into each surface rather than into the node as a group) and an optional rounded clip with per-corner radii, evaluated per pixel. A node's translation is rounded to whole pixels, so settled nodes are sharp.

## Window management

`protocol/wm.rs` serves `limen_window_management_v1` (see `limen-protocols/docs/window-management.md`).

- **Trust.** limen listens on a second socket for the window manager (`--wm-socket NAME`, default: the main socket's name with `-wm` appended; printed as `LIMEN_WM_DISPLAY=` at start). Clients accepted there are marked privileged; `GlobalDispatch::can_view` shows the global only to them. A second bind gets `already_bound`.
- **Update sequence.** limen keeps what it last told the WM about each window, the output, the seat and each layer. After every dispatch, if the WM is idle and something differs (or a one-shot event such as a triggered binding is queued, or the WM sent `update_dirty`), limen sends the differences, then `update_start`. So state events never arrive during an update. Update-state requests go into the transaction; requests outside an update are `sequence_order`.
- **Holds**, each until the update that reported the thing is finished, or a timeout (`HoldTimeouts`, 300 ms by default): a new window's initial configure; a window commit whose content size differs from the last one (a smithay commit blocker keeps the old buffer on screen; decorations committed after `sync_next_commit` are blocked until the same update and appear in the same frame); the seat's input after a triggered binding (queued, then replayed). An update open longer than 10 s gets `unresponsive`.
- **Nodes.** A node object starts shown, whether its window is new or was there before the WM bound; of an existing window it keeps position, size, scale, opacity, clip and stacking, so a window the previous WM hid comes back with the next one.
- **No WM.** Until a WM has placed a window, it is not shown; `--fallback-placement` puts such windows into columns (the step-1 behaviour, used by tests). When the WM goes away, windows keep their place, stacking and focus, holds are released, and a new WM is told the whole state in its first update.
- **Motion.** Each node has position, box size, scale, opacity and clip as `motion::Animated` values. The default motion is a critically damped spring of stiffness 800/s² (about a third of a second for a few hundred pixels). Springs are solved in closed form and keep their velocity on a retarget; timed motion follows a cubic Bézier; direct mode freezes the position, takes positions from the WM and hands back to the spring with the release velocity.
- **Layers.** smithay's `LayerMap` arranges layer surfaces and gives the usable area; the WM can override a layer's position or hide it. Background and bottom layers draw below the nodes, top and overlay above.
- **Input.** Key bindings are matched with xkbcommon before delivery (produced keysym minus consumed modifiers, or the level-1 keysym with exact modifiers). Keyboard focus follows the WM, except that an exclusive top or overlay layer surface takes it. A focused window is activated at once (its first configure already says so) but gets `wl_keyboard.enter` only once it has mapped. Pointer bindings and pointer operations drive drags. Hit testing uses where surfaces are drawn; input regions are not looked at yet.

Not acted on yet: session lock events are never sent (there is no lock yet); outputs and seats are never removed (there is one of each).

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

- Scenario tests run `limen` headless inside the test process (each with its own runtime directory and sockets under `/tmp/victi-test-limen-*`, so they run in parallel) and start the stub client, and later `metator`, as child processes. A test window manager (`tests/support/wm.rs`) runs on the test thread and is pumped after every turn of the compositor's loop, so a test decides when it answers. Tests check geometry from the scene, what clients and the window manager were told, and pictures, against references with a tolerance. Pictures go to `target/scenarios/`.
- The headless backend has a manual clock (`Options::manual_clock`): motion time moves only with `Limen::advance_clock`, so a test steps an animation frame by frame and gets the same positions every run. `Options::record_frames` keeps every rendered frame's node boxes. Input is injected with `backend::TestInput` (keys and buttons by Linux code, pointer positions).
- Rendering uses a software Vulkan adapter (lavapipe) by default; `LIMEN_TEST_GPU=hardware` runs on the GPU. `LIMEN_UPDATE_REFERENCES=1` rewrites `tests/references/`.
- Tests drive the `limen` binary itself (arguments, SIGTERM, the screenshot on exit, the debug socket).
- The debug socket (`src/debug.rs`, `--debug-socket NAME`) is how scenarios outside the process look at limen: `state` returns the scene as JSON (node boxes as drawn, targets, focus, layers, usable area, whether everything has settled), `screenshot` and `dump` write the last frame as PNG, `key`, `pointer` and `button` inject input through the same path as a device. `victi-session/tests/scenarios` runs the whole session on it.
- Lock scenarios: the lock client dying, an output removed while locked.
- Hardware-only checks (direct scanout, VRR, sleep, hot-plug) are run by hand on a test machine.

## First milestone

DRM backend on NVIDIA, shm and dmabuf import, the compose and present passes, one output, keyboard and pointer, `xdg-shell`, `layer-shell`, a minimal `limen_window_management_v1`, one material (blur with rounding and tint), the headless backend and one scenario test.

Done so far: the headless backend, shm import, compose and present, `xdg-shell`, `layer-shell`, `limen_window_management_v1` with motion, input from tests. Left: DRM, dmabuf, libinput, the material.

## Open

- One thread, or a render thread per output.
- Whether to implement smithay's renderer traits on top of the wgpu renderer to reuse its helpers, or stay fully separate. For now separate: the protocol side already gets what it needs without them (`on_commit_buffer_handler` keeps buffers, damage and the surface view; `desktop::Window` and `PopupManager` give geometry, popups, frame callbacks and presentation feedback). The traits would buy smithay's damage tracker and element rendering, which assume one texture per surface drawn straight to the output, not a linear working image with passes and materials. Revisit if direct scanout or screencopy helpers turn out to need them.
- The exact path for wgpu output to DRM (GBM-allocated or Vulkan-allocated images).
- Direct scanout and explicit sync: in which milestone.
- Node opacity is multiplied into each surface of the node, so overlapping surfaces of one node (a decoration under a translucent window) fade unlike a flattened picture would. Drawing a node into its own image first would fix that at the cost of one image per fading node.
