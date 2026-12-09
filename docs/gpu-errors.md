# GPU errors and a lost device

What limen does when wgpu rejects work, and when the GPU device is lost. Code: `src/render/errors.rs`, `src/render/frame.rs` (`render`), `src/render/device.rs`, `src/gpu_loss.rs`.

## Why it matters

wgpu reports a validation or out-of-memory error to the innermost error scope of the calling thread, else to the device's uncaptured-error handler. Nothing returns it to the caller. A rejected `Queue::submit` drops the whole submission (wgpu-core `queue.rs`: the first error breaks out of the submission), including the dmabuf acquire and release barriers in it. So a frame whose encoding failed was never drawn, and before these changes limen did not know: the damage tracker, the history of the output's images and the kept glass capture all believed it drawn, DRM committed the slot with whatever it held, and the output kept stale pixels until something repainted it in full. One client's oversized `wl_shm` buffer, or one wrong scissor of limen's own, froze an output this way.

## Frames

Every frame runs inside an error scope of validation, out-of-memory and internal errors (`errors::Scope`). If the scope caught anything, the frame was not drawn:

- what its encoding touched is forgotten: the damage tracker and the target's history (`OutputRenderState::forget`, so the next attempt paints in full), and the kept glass capture;
- the errors are counted (`Renderer::gpu_errors`); the first is logged as an error with its full message, later ones once per power of two, so an error repeated every frame cannot flood the log;
- the frame is drawn again at once, each time with less:
  1. in full (a partial repaint's plan may have been wrong, as one for a glass capture at an output's edge was);
  2. without the client surfaces whose contents changed since the last frame that was drawn (or that it did not show);
  3. without any client surface (the background and the cursor).

  Surfaces left out are quarantined: not drawn until they commit again (`Renderer::quarantine`, keyed by surface and commit). The first attempt the GPU takes is the frame.
- Only when every attempt fails is the outcome `FrameOutcome::Failed`: nothing is committed or presented (DRM gives the slot back, the presentation feedback is discarded), captures wait for the next frame, frame callbacks still go out, and the next frame is asked for. A failure that persists (an error of limen's own in the present pass) repeats at the output's rate, with the log rate-limited.

Each import (an shm upload, a dmabuf's wrapping) runs in a scope of its own inside the frame's: a buffer the GPU refuses is that surface's failure, not the frame's. The surface is not drawn until it commits again, and the frame goes on. This is the generic defence against a buffer like a 40000x1 `wl_shm` one, beyond every device's texture limit; the size check at import is on the work branch.

Errors outside every scope (outside frames: a capture, the nested backend's present) reach the uncaptured-error handler, which counts them (`GpuDevice::uncaptured_errors`) and logs like the frame path.

## The card out of memory

wgpu reports `OutOfMemory` like any other error, to the scope of the thread that asked, and hands back an object that is invalid. Until this was handled (found in a soak run, seen in a real session and on the card in the soak's GPU run while a game held its memory), a frame that failed for memory went through the attempts above: the clients whose surfaces had changed were left out "until they commit again" (537 times in 71 s), though they had done nothing wrong; a capture's staging image that the card refused was cached and failed every later capture of that size; and nothing waited, so the card was asked again at every refresh. Code: `src/render/memory.rs` (`CardMemory`), the frame path in `src/render/frame.rs`, `material::encode_layers`, `capture::gpu`. The rule mirrors scaena's (`scaena/victi/runtime.md`, "The card out of memory"):

- **Nothing the card had no memory for is used or kept.** Each allocation class runs in an out-of-memory scope of its own (`memory::catch_oom`, other errors still reach the frame's scope) or is told apart in the frame's scope (`memory::out_of_memory`).
- **A client's buffer** (`import`: the texture an shm buffer is copied into, a dmabuf's import): the surface keeps the texture of its last content and is drawn from it (a dmabuf it held is released only once the new one is in); the new buffer is tried again after 100 ms, 500 ms, 2 s, then every 5 s, a newer commit at once. It is not quarantined.
- **Glass captures** (`blur`: the sharp base and the blur ladder): for 30 s after the card last refused anything (`LEAN_FOR`), frames are *lean*: no capture is taken, and glass is drawn without blur or refraction, as its tint over what is behind, in its shape and opacity (the fill pipeline of high contrast, with the tint's own alpha). A luminance ceiling (materials version 3) still holds there, as a hard one: what is behind shows at the ceiling's luminance of its strength (`tone::a_ceiling_holds_on_lean_glass`); saturation and the floor are left out. Going lean and coming back repaint every output in full.
- **A frame's working image** (`frame`): the output's glass images and working image go, and the frame is tried again at once, lean; if that fails too, nothing is committed or presented (the output keeps its last frame, never a partial or empty one; DRM gives the slot back, the feedback is `discarded`) and no frame is tried before the back-off is over (100 ms, 500 ms, 2 s, every 5 s), however much clients commit meanwhile.
- **A screen capture's images** (`capture`: an shm capture's staging image and readback buffer, a dmabuf target's import): the capture fails to its client (`failed`, `unknown`), which may retry; nothing of it is cached.
- **Said once per episode**: `the card is out of memory (WHAT): ...` at the first refusal, `the card has memory again: frames are drawn whole` (with the seconds and the count) at the first whole frame after it; refusals in between are debug lines. The debug state's `gpu.memory` says `short`, `lean`, `episodes`, `refused` per class.
- **Never an exit**: an episode changes what is drawn, not what runs.

Tested on any device with the test hook (`CardMemory::fail_next`; the debug socket's `test-alloc-fail CLASS N` with `LIMEN_TEST_HOOKS=1`): the next N allocations of a class report out of memory (imports and frames before anything is written, captures and blur images after they were made). `tests/perf/memory.rs`: a refused import keeps the terminal's last content, is tried at most three times in 400 ms, and shows the same buffer by itself once the card takes it; a refused blur ladder draws the bar's glass within 3 levels of its tint over the sharp wallpaper (the same scene with `max_blur_radius` 0), with the damage check on, and with the blur again once frames are whole, in one episode; a refused frame presents nothing, keeps the last picture, is tried 2 to 4 times in 400 ms (not at 60 Hz), and is drawn by itself once the card has room. `tests/capture`: `a_capture_the_card_has_no_memory_for_fails_cleanly` (the client gets `failed`, its next capture equals the screenshot). None of them makes a GPU error.

**The DRM backend's scan-out images** (`backend/drm/oom.rs`; `alloc.rs`, `mod.rs` `build_surface`, `left_waiting`, `retry_for_memory`). Before, one the card refused at a modeset left that output undriven until the next rescan of the outputs (a hotplug, a mode change): on a machine where nothing is plugged in, dark for good. Now:

- an allocation refused for memory (a Vulkan `ERROR_OUT_OF_DEVICE_MEMORY` or `ERROR_OUT_OF_HOST_MEMORY` from `vkCreateImage`/`vkAllocateMemory`, wgpu-hal's `OutOfMemory` from importing a GBM buffer, `ENOMEM` from `gbm_bo_create` or `ADDFB2`; `oom::is_out_of_memory`) is tried once more, after limen let go of every output's glass images (made again by the next frames, painted in full) and polled the device, so that what was dropped is destroyed;
- the buffers made before a failed one go with their framebuffers (before, an error on the second or third image of a swapchain left the first ones registered with the kernel, which kept their memory);
- an output still without buffers for memory stays listed in the debug state's `backend.without_crtc` with `for_memory: true` and is tried again by itself after 1, 2, 5, 10, then every 30 s (`oom::RETRY_AFTER`), until it is driven (logged: `the outputs that waited for memory have scan-out buffers again`) or no longer wants a pipe. Other failures (no format, a refused `ADDFB2`) still wait for the next rescan, as before.

Tested in isolation (`backend::drm::oom::tests`: which errors count as memory, one more try after freeing and never more, nothing freed for another error, the back-off). **Not proven on hardware**: this cannot run without a display, and a real `VK_ERROR_OUT_OF_DEVICE_MEMORY` was not made on the RTX 4060 (it is a desktop in daily use; filling it froze a game during a soak run), so what the NVIDIA driver does on the way (a submission refused, a lost device, whether freeing the glass images is enough room for three scan-out images) is only what wgpu and the driver's documentation say.

## In tests

GPU errors are fatal in tests:

- the scenario harness (`tests/scenarios/harness.rs`, shared by every target) runs each turn of its compositor's loop inside an error scope of the test's thread (wgpu 30's scopes are thread-local, so a test sees only its own compositor's errors, also on the shared device) and fails the test with the message of anything it caught, of any uncaptured error, and of any error the renderer caught and handled itself, unless the test expects them (`Compositor::allow_gpu_errors`);
- a limen started as a child process by a test (the CLI and nested tests) gets `LIMEN_GPU_ERRORS_FATAL=1` and panics on its first error.

`Renderer::inject_invalid_draw` makes a draw the GPU rejects, for tests: an import (an oversized texture), a scissor outside the working image (an error no surface caused), or a surface's draw (a bind group wgpu refuses, until the surface commits again). `tests/perf/errors.rs` shows that each is survived without a stale frame: every frame is checked against a full repaint, no frame fails, and the surface comes back with its next commit.

When this was turned on, the whole suite passed on lavapipe and on the RTX 4060 with no new failure: no test had been reaching a validation error. The cases it now catches (an oversized shm buffer, a scissor outside the working image) were found by reading.

### Validation layers

None are installed on the test host (no `/usr/share/vulkan/explicit_layer.d`, `vulkaninfo` lists no `VK_LAYER_KHRONOS_validation`), and nothing may be installed there. wgpu enables the layer when asked through its own environment (`WGPU_VALIDATION=1`, read by `InstanceDescriptor::new_without_display_handle_from_env`, which limen uses); with the layer installed, a validation message then comes as an uncaptured or scoped error and fails the test like any other. No limen-specific switch was added, since it could not be run.

## A lost device

A device is lost when the GPU resets (an NVIDIA Xid, a hung shader, a reset at resume) or its driver fails. wgpu then drops every submission silently (its `DeviceLost` errors go to the device-lost callback, not to a scope), and panics in `Device::poll` (wgpu 30 handles every poll error but a timeout as fatal). limen polled without a guard while client buffers retired and while captures ran, so a loss took the whole session down.

- **Noticed**: the device-lost callback, a poll that failed (every poll goes through `GpuDevice::poll` or `wait_for_gpu`, which catch the panic), or the test hooks (`GpuDevice::lose_on_next_submit`, `lose_for_test`, which call `Device::destroy`). `GpuDevice::is_lost`.
- **Nothing more is done with it**: buffers waiting for the GPU go back to their clients at once (the GPU will never read them again); captures in flight fail (their clients may retry); a frame whose submission found the device lost is `Failed`; dropping a lost device leaks it instead of waiting.
- **The session goes on**: while no device draws, a 16 ms tick runs every output's frame without drawing, so frame callbacks and presentation feedback keep flowing; input, clients, the window manager and the lock work as before.
- **A new device** is made after the dispatch that noticed the loss, with everything that lives on one: the renderer (pipelines, dmabuf importer), the backend's images (headless targets; on DRM a new Vulkan context, sync-file exporter and scan-out buffers, every output with a modeset; nested: below), the cursor images, the capture pipelines and window captures. Every output paints its next frame in full. Each surface's texture remembers its device (`SurfaceTexture::device`); on the new one the buffer the surface still holds (shm contents, dmabufs) is imported again at its next draw. Clients are told nothing.
- **Bounded**: at most five tries, waiting 250 ms, 500 ms, 1 s, 2 s between them; a device lost again within a minute of a recovery counts as the same trouble. Then limen gives up loudly (`GIVING UP on the GPU`) and the session keeps running without drawing.

- **The nested backend** (`NestedBackend::recreate_gpu`): each window's Vulkan swapchain is dropped (on a thread, waited for at most 10 s, since wgpu-hal waits for the old device to be idle) and a new Vulkan surface of a new instance gets a new swapchain on the new device, chosen as at start (the host's GPU where it can present to every window); a window presenting through `wl_shm` keeps its buffers (they are the host's) and makes a new staging buffer. Each output's frame texture and renderer state go, so the next frame is drawn and presented in full. If the old swapchains do not go in time, the windows present through `wl_shm` (`--nested-present auto`), or the try fails and is repeated (`wsi`).

Tested in `tests/device_loss` (a process of its own, one test at a time, since devices are made and dropped there; on lavapipe and on the RTX 4060): a loss at a submission and between frames is replaced and the picture afterwards is the same as before (the wallpaper, never committed again, comes from the shm buffer its surface holds); frame callbacks keep coming; a device that cannot be replaced (a hook makes every new one fail) leaves the session running, with frame callbacks and window manager updates. `tests/nested` loses the device of a nested limen (a child process; the debug socket's `test-lose-gpu now|submit`, only with `LIMEN_TEST_HOOKS=1`) through WSI and through shm: a new device takes over, the presentation path is the same kind as before, and the host shows the nested frame pixel for pixel again (`a_lost_device_is_replaced_in_a_nested_limen`, `..._through_shm`).

What remains:

- **The DRM backend's recovery** (a new device, context, exporter and every output rebuilt and modeset) has not run on a display; it is on the checklist of `docs/drm.md`.
- A real hal-level loss (which makes `poll` panic) cannot be made by a hook; the guard is unit-tested with a panicking call, and `Device::destroy` exercises everything after it.
- Pipelines are compiled again on the new device at once (a few hundred milliseconds); nothing is cached across devices.
