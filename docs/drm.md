# limen on DRM/KMS

`limen --backend drm` runs a real session on a virtual terminal: limen is the DRM master, drives one monitor with atomic KMS commits, renders with its own wgpu pipeline into images it allocated itself, and takes input from libinput. This document describes the design, what has been proven without a display, and the procedure for the first run on the display, which needs a person at the machine.

Code: `src/backend/drm/`. Test: `tests/scenarios/scanout.rs`. First-run script: `tools/drm-first-run.sh`.

## Design

### The problem

wgpu presents to window systems, not to KMS. limen therefore allocates the images KMS scans out, wraps them as wgpu textures, renders into them with the ordinary pipeline (compose and materials into the linear `Rgba16Float` working image, then the present pass), and hands them to KMS as framebuffers.

### Pieces

| File | What |
|---|---|
| `mod.rs` | `DrmBackend`: session, card, output, frames, page flips, VT switches, hotplug, input |
| `gpu.rs` | the Vulkan adapter that drives the card (`VK_EXT_physical_device_drm` nodes = the card's `st_rdev`), raw `ash` handles of the wgpu device |
| `alloc.rs` | scan-out images: Vulkan-allocated (main path) or GBM-allocated (fallback), wrapped for wgpu; ownership barriers |
| `sync.rs` | sync files for `IN_FENCE_FD` from a `SYNC_FD` semaphore; `SYNC_IOC_FILE_INFO`, poll |
| `kms.rs` | reading connectors, CRTCs, planes, properties, `IN_FORMATS`; `ADDFB2`; atomic commits; mode blobs |
| `atomic.rs` | atomic requests built from a property table (pure) |
| `formats.rs` | DRM fourcc to wgpu/Vulkan format, `IN_FORMATS` parsing, modifier intersection, format choice (pure) |
| `mode.rs` | mode choice (pure) |
| `swapchain.rs` | three buffers: free, drawing, queued, on screen; buffer age (pure) |
| `clock.rs` | frame clock from page-flip timestamps (pure) |
| `session.rs` | when an output may draw and commit: session, connector, power, flip in flight, failures (pure) |
| `hotplug.rs` | connector readings compared, which connector to drive (pure) |
| `input.rs` | libinput events into `InputEvent`, the backend's own keys, device settings |
| `cursor.rs` | the software cursor drawn over each frame |
| `edid.rs` | make, model and serial number from a monitor's EDID |
| `probe.rs` | `limen --drm-probe` |
| `readback.rs` | scan-out images back to RGBA (tests, `--screenshot-on-exit`) |

### Start

1. libseat (smithay's `LibSeatSession`; logind where seatd is not running, as on the test machine) opens a session on the seat of the console limen was started from. Without one (ssh, a terminal inside another compositor whose session already has a controller) limen exits with a message.
2. The card: `--drm-device`, else the seat's primary GPU from udev. Opened through the session (logind hands out the fd and makes limen master while the VT is active). Atomic and universal planes are required.
3. The GPU: the Vulkan device whose `VK_EXT_physical_device_drm` primary or render node is the card's, opened by `GpuDevice::from_adapter` (the same path as the headless device, through `hal::vulkan::Adapter::open_with_callback`, with `VK_KHR_external_semaphore_fd` and `VK_EXT_queue_family_foreign` added when present).
4. KMS state is read (connectors force-probed), with each connector's EDID (`edid.rs`: make as the PNP manufacturer ID, model from the product-name descriptor or the product code, serial from the serial descriptor or the numeric serial). The output is named after its connector (`DP-1`); the window manager gets that name and the EDID's make, model and serial (`limen_output_v1.name`, `identity`). The connector: `--drm-connector`, else the first connected one with modes. Its CRTC: the one driving it now if possible (no reallocation), else the first possible. The CRTC's primary plane (the one already on it first). The mode: `--drm-mode`, else the preferred mode at its highest refresh rate, else the largest, fastest progressive mode.
5. Format: the plane's `IN_FORMATS` intersected with the modifiers Vulkan can render and export (`VkDrmFormatModifierPropertiesListEXT` with `COLOR_ATTACHMENT | TRANSFER_SRC`, then `vkGetPhysicalDeviceImageFormatProperties2` with `VkPhysicalDeviceImageDrmFormatModifierInfoEXT` and `DMA_BUF` external info, `EXPORTABLE`). Order with `--drm-format auto`: `XBGR2101010`, `XRGB2101010`, `XRGB8888`, `XBGR8888`, `ARGB8888`, `ABGR8888`; `8bit` skips the first two. `XRGB2101010` has no wgpu format: it is rendered as `Rgb10a2Unorm` and the present pass swaps red and blue (`OutputEncoding::swap_rb`).
6. Buffers: three images per output (`BUFFERS`), each registered with `ADDFB2` (with modifiers). Allocators in order: Vulkan, then GBM (`--drm-allocator` picks one).
7. The `TEST_ONLY` ladder (needs master, so only while the session is active): for each format choice (the preferred one, then 8 bits) and each allocator, a `TEST_ONLY | ALLOW_MODESET` commit of the full modeset; refused, then without resetting colour state; refused, then touching only the pipe. The first configuration the driver accepts is used. If none is accepted, the first that allocated is tried anyway and the refusals are logged.

### A frame

1. A change asks for a frame. If no flip is pending, an idle callback draws at once; otherwise the flip's completion does.
2. A free buffer is acquired; if KMS had it (released earlier), an acquire barrier moves it from `VK_QUEUE_FAMILY_FOREIGN_EXT` in `GENERAL` back to wgpu's queue in `COLOR_ATTACHMENT_OPTIMAL`.
3. `Limen::output_due` renders into it with `render_frame`, as headless. Unchanged: the buffer goes back.
4. The software cursor (an arrow, white with a black outline) is drawn into the buffer, then a release barrier hands it to the foreign queue family in `GENERAL`; both in one submission, with the exportable semaphore added to its signal list (`hal::vulkan::Queue::add_signal_semaphore`). After the submit the semaphore is exported as a sync file (`vkGetSemaphoreFdKHR`, `SYNC_FD`). Staging and submitting happen under the device's submission lock (`GpuDevice::submission_lock`, held by every submission limen makes): wgpu-hal gives a staged semaphore to the next submission on the queue, whichever thread makes it (`SyncFdExporter::submit`).
5. The commit: a full modeset (`ALLOW_MODESET | PAGE_FLIP_EVENT`, blocking) when one is needed, else a flip (`NONBLOCK | PAGE_FLIP_EVENT`): the plane's `FB_ID`, `SRC_*`, `CRTC_*` and `IN_FENCE_FD`. Without a sync file (`--drm-no-fence`, no `VK_KHR_external_semaphore_fd`, no `IN_FENCE_FD` property, or the driver refused a fence once) limen waits for the GPU on the CPU first.
6. The page-flip event (`CLOCK_MONOTONIC`, vblank sequence) moves the buffer on screen, frees the previous one, feeds the frame clock and answers presentation feedback (`Vsync | HwClock | HwCompletion`, the measured refresh interval). If no event comes within a second, a watchdog goes on without it and logs it.

A modeset also turns off what limen does not drive: other connectors and CRTCs, every other plane (the previous master's cursor plane), and resets gamma/degamma LUTs, colour matrix, HDR metadata, colorspace, plane rotation and alpha if the previous master changed them.

### Session, VT switches, hotplug, power

- Ctrl+Alt+F1..F12 switch VTs (`Session::change_vt`), Ctrl+Alt+Backspace stops limen. They are matched on evdev codes before xkb and before any input hold, and never reach clients.
- Switched away (`PauseSession`): limen is no longer master; no commits; libinput is suspended; the seat gets releases for every key held (their releases would never come); a flip in flight is forgotten; the tested configuration is forgotten.
- Back (`ActivateSession`): stale DRM events are drained, libinput resumes, KMS state is re-read (connectors may have changed), the buffers are tested again (`TEST_ONLY`, rebuilt if refused), the damage is reset and a full frame with a full modeset follows.
- Hotplug: a udev change event of the card re-reads the connectors. The driven one gone: the pipe is turned off and frames stop, or another connected connector is driven. A new one: driven if nothing is, or if it is the `--drm-connector` one. Modes changed: a new modeset. A new mode size changes the output's mode and the scene's output area.
- Commit failures: retried with a modeset and a fresh test; after three in a row the output waits for a VT switch, hotplug or power change.
- DPMS: `DrmBackend::set_power(false)` commits `ACTIVE=0` with the plane off; `true` is a modeset. Nothing calls it yet (a hook for idle and power settings).

### Input

libinput through smithay (`LibinputInputBackend`, devices opened through the session). Keys, relative and absolute pointer motion, buttons and scrolling become the `InputEvent`s tests inject (`Limen::inject`), so the seat sees one input path. The pointer position is kept by the backend, clamped to the output. Touchpads: tap to click on (`--no-tap`), natural scrolling off (`--natural-scroll`). The keymap is xkbcommon's default, which honours `XKB_DEFAULT_LAYOUT` and friends.

### Hooks left open

- VRR: `--drm-vrr` sets `VRR_ENABLED` on the CRTC when the connector says `vrr_capable`; the frame clock does not schedule for it yet.
- HDR: `render::Transfer` has only sRGB; PQ goes there, with `HDR_OUTPUT_METADATA` and `Colorspace` (already reset by every modeset).
- Cursor plane, overlay planes, direct scanout of client buffers: not used; the cursor is drawn into each frame, so moving the pointer repaints.
- One output: the scene knows one output; other connectors are turned off.
- Client cursor surfaces are not drawn; the arrow is always shown.
- `FrameClock::render_deadline` (draw later, closer to the vblank) is not used: frames are drawn as soon as they may be.

## wgpu 30 and wgpu-hal facts this rests on

Read from the wgpu 30.0.2 / wgpu-hal 30.0.2 / ash 0.38 sources:

- `wgpu::Instance::enumerate_adapters` is `async`; `wgpu::Adapter::as_hal::<Vulkan>()` gives `hal::vulkan::Adapter` with `physical_device_capabilities().supports_extension()`, `shared_instance().raw_instance()` (`ash::Instance`) and `raw_physical_device()`.
- `hal::vulkan::Adapter::open_with_callback(features, limits, memory_hints, callback)`: the callback gets `CreateDeviceCallbackArgs { extensions, device_features, queue_create_infos, create_info }` and may add extensions; then `wgpu::Adapter::create_device_from_hal(open, &descriptor)`.
- wgpu-hal enables `VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf` and `VK_EXT_image_drm_format_modifier` by itself when present and then offers `Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF`. It does not enable `VK_KHR_external_semaphore_fd`.
- `hal::vulkan::Device::texture_from_raw(image, &hal::TextureDescriptor, drop_callback, TextureMemory)`: with `drop_callback: None` and `TextureMemory::Dedicated(memory)` wgpu-hal destroys image and frees memory when the texture is dropped and the GPU is done. The image must match the descriptor: usage `COLOR_TARGET | COPY_SRC` maps to `COLOR_ATTACHMENT | TRANSFER_SRC`, no view formats unless `MUTABLE_FORMAT`.
- `wgpu::Device::create_texture_from_hal::<Vulkan>(hal_texture, &desc, initial_state)`: textures from hal count as initialized (never cleared); `initial_state` is the source state of the first barrier (`UNINITIALIZED` = from `UNDEFINED`).
- `hal::vulkan::Device::texture_from_dmabuf_fd(fd, desc, modifier, stride, offset)`: one memory plane only, needs `VULKAN_EXTERNAL_MEMORY_DMA_BUF`.
- `hal::vulkan::Queue::add_signal_semaphore(semaphore, None)` adds a binary semaphore to the next `Queue::submit`; `remove_signal_semaphore` returns whether it was still pending (false = a submit took it). `add_wait_semaphore` is the counterpart. The lists live on the queue (behind wgpu-hal's mutexes): any thread's next submission takes what is staged, including the one `Queue::on_submitted_work_done` and `Buffer::map_async` make to flush pending writes. So a semaphore is staged only under a lock that every submission on the device holds.
- wgpu serialises its own `vkQueueSubmit` calls (wgpu-core holds the queue's pending-writes lock across the hal submit) and calls `vkQueueWaitIdle` only when the queue is dropped. `vkDeviceWaitIdle` would need every queue of the device to be left alone by other threads; limen does not call it.
- `CommandEncoder::as_hal_mut` panics if the same encoder also records through wgpu: barriers go on encoders of their own, submitted in order in one `Queue::submit`.
- `hal::vulkan::Device::queue_family_index()`, `raw_device()`, `enabled_device_extensions()`; `wgpu::Device`, `wgpu::Queue` are `Clone`.
- `ash::vk::*Flags` have no `const` `union`; use `from_raw(a.as_raw() | b.as_raw())` in constants.
- wgpu's own `drm` feature (`SurfaceTargetUnsafe::Drm`, `VK_EXT_acquire_drm_display`) hands the CRTC to the Vulkan driver: no atomic commits of limen's own. Not used.

## What was proven without a display

Machine: the test machine, RTX 4060, NVIDIA open kernel module and Vulkan driver 620.73.04, kernel 7.3.6, `nvidia_drm.modeset=Y`, mesa 26.3.1 (lavapipe and GBM loader). Tests run as a separate account, which has the render node (`renderD128`, mode 666) but not the card node (`card0` is `root:video 660` with an ACL for the desktop user only).

| Claim | How | Result |
|---|---|---|
| Vulkan allocates exportable scan-out images with a DRM modifier | `--drm-probe`, `scanout_image_matches_the_headless_frame` | NVIDIA: 6 block-linear modifiers (`0x300000000606010`..`15`) render+export for `XRGB8888`, `XBGR8888`, `ARGB8888`, `ABGR8888`, `XBGR2101010`, `XRGB2101010` (as `A2B10G10R10`); `LINEAR` is listed but not renderable+exportable. The driver picks `0x300000000606014` (block height 4), one plane, stride 7680 at 1920 px. lavapipe: `LINEAR`. |
| wrapped as a wgpu texture and drawn through the normal pipeline, the dmabuf holds the frame | the showcase scene (test pattern under glass with blur, refraction, tint, rim) drawn into scan-out images in `XRGB8888`, `XBGR2101010`, `XRGB2101010`; the dmabuf imported into a second, independent Vulkan device and read back | equal to the headless frame within 1 (8 and 10 bits, swap included) on NVIDIA and lavapipe; also by `mmap` on lavapipe (linear) |
| frames round a three-image swapchain with release/acquire ownership transfers | `swapchain_frames_with_ownership_transfers`: 7 frames, acquire before, release (with a sync file) after, each image read back from a second device | equal within 1, NVIDIA and lavapipe |
| GBM fallback | `gbm_scanout_image_matches_the_headless_frame`: GBM (nvidia backend) on the render node allocates `XRGB8888` with `0x300000000606014`, imported with `texture_from_dmabuf_fd`, drawn, read back from a second device | equal within 1 |
| sync file from wgpu | `sync_file_from_a_wgpu_submission_signals`: 5 frames of 16 clears of a 4096² `Rgba16Float` target | NVIDIA: a real sync file (timeline `NVIDIA-nvidia.semaphore_surface`, 1 fence, status 0 = pending at export, 1 after `poll`); the semaphore is reused every frame; an empty submission signals too. lavapipe: an already-signalled sync file |
| the sync file covers its own frame while other threads submit to the device | `sync_file_covers_its_own_submission_on_a_shared_device`: three threads submit empty work as fast as they can; 40 frames of 32 clears of 4096² `Rgba16Float` (about 15 ms each); when a frame's sync file signals, its submission must be done | NVIDIA: passes; with the other threads submitting past the lock, it fails on the first frame (an earlier empty submission took the semaphore) |
| the DRM driver takes the Vulkan dmabuf | `exported_image_becomes_a_framebuffer`, probe: `DRM_IOCTL_PRIME_FD_TO_HANDLE` on the render node | GEM handle for both Vulkan- and GBM-allocated buffers |
| the right GPU is found | probe | `VK_EXT_physical_device_drm`: primary 226:0, render 226:128 = `card0`/`renderD128` |
| pure logic | unit tests | mode choice, refresh from timings, `IN_FORMATS` parse (including >64 formats), modifier intersection and format choice, atomic modeset/flip/power-off/disable requests against a fake property table (including turning off a previous master's planes and CRTCs, colour reset, missing `IN_FENCE_FD`), swapchain rotation and ages, frame clock (measured refresh, missed vblanks, wrap of the 32-bit counter, prediction, deadline), session machine (VT switch with a late flip event, start inactive, hotplug while away, power off during a flip, giving up after failures), hotplug diff and plan, VT keys, CRTC and primary plane choice, pixel decoding |
| `--backend drm` fails safely without a seat | run over ssh | "cannot open a seat session (... Function not implemented)", exit 1, nothing opened |

Not proven, and why:

- `ADDFB2` on the card, the plane's real `IN_FORMATS`, `IN_FENCE_FD` presence, any `TEST_ONLY` or real commit, page-flip events, VT switching, hotplug, libinput: the card node cannot be opened as the test account (EACCES), and commits need master, which must not be taken on the maintainer's desktop. The probe does the non-master part (`ADDFB2`/`RMFB` included) when run as the desktop user (step 0 below).
- GBM mapping (`gbm_bo_map`) of NVIDIA block-linear buffers fails (EAGAIN, EEXIST, ENOENT): not a readback path on NVIDIA; the second Vulkan device is.
- No Vulkan validation layers are installed on the host, so the barriers and the hal wrapping were not run under validation.

## First run

Everything below is done by a person at the machine. In the examples niri runs on tty2 (`loginctl`: session 2, seat0, tty2).

The binaries are in `/tmp/limen-drm/` (`limen`, `stub-client`, `drm-first-run.sh`; built from a work branch). If `/tmp` was cleared: build `cargo build --release` in a checkout of `limen` on `drm` (with `limen-protocols` next to it) and use `target/release`.

### 0. The probe, inside niri (safe)

In a terminal in niri, as the desktop user:

```
/tmp/limen-drm/limen --drm-probe | tee ~/limen-probe.txt
```

It opens `card0` without a seat. niri is master, so the probe is not; it reads KMS state, intersects the primary plane's `IN_FORMATS` with Vulkan, allocates one image with each allocator, registers it as a framebuffer and removes it, and exports a sync file. Nothing on screen changes. Look for:

- `DRM master: not master` (if it says it had become master, nobody was master; it dropped master at once);
- `atomic modesetting: yes`;
- the HDMI-A-1 modes and `<- chosen`;
- the primary plane's formats, `IN_FENCE_FD true`, and `common modifiers` non-empty;
- `ADDFB2 on the card: ok` for `Vulkan` and for `Gbm`. A `FAILED` with errno 22 for Vulkan only means nvidia-drm refuses Vulkan-allocated memory for scan-out; limen then uses GBM by itself.

### 1. The first run, from a text console

1. Ctrl+Alt+F3 (a free VT). Log in as the desktop user.
2. Run:
   ```
   /tmp/limen-drm/drm-first-run.sh ~/limen-run-1 --drm-format xrgb8888
   ```
   The script writes the probe, starts limen on DRM for 30 s (`LIMEN_SECONDS`) with a test pattern window and a glass window over it (`--fallback-placement`), then limen stops by itself and the console comes back. Move the mouse: an arrow follows. The first run uses 8 bits, the most common scan-out path.
3. Back to niri: Ctrl+Alt+F2. This works at any time while limen runs (limen switches the VT); afterwards from the console as usual.
4. If everything worked, run once more with the defaults (10 bits, fences): `/tmp/limen-drm/drm-first-run.sh ~/limen-run-2`.

Ways out, from gentlest: wait for the 30 s; Ctrl+Alt+Backspace (limen stops); Ctrl+Alt+F2 (switch to niri, limen keeps running in the background until its timeout); from another machine `ssh` in and `pkill -TERM limen` (or `pkill -KILL limen`). When limen exits, logind gives the VT back to the text console and niri re-modesets when its VT is activated.

### What to collect

The run directory (`~/limen-run-N/`): `environment.txt`, `probe.txt`, `limen.log` (log level `info,limen=debug`), `limen.stdout`, `client.log`, `kernel.log` (`journalctl -k` of the last 10 minutes, or `dmesg`), `last-frame.png` (the last frame limen showed, read back from the scan-out image at exit), `result.txt`, `highlights.txt`. Also say what was on screen.

### How it can fail on NVIDIA, and what each failure means

| Symptom | Log | Meaning | Next |
|---|---|---|---|
| exits at once: "cannot open a seat session" | | not a console login, or the session already has a controller | log in on a free VT |
| exits: "the DRM driver does not offer atomic modesetting" | | `nvidia_drm.modeset` off | (not the case on the test machine) |
| "cannot make scan-out buffers ... ADDFB2 ... Vulkan" then "output configured ... allocator=Gbm" | | nvidia-drm cannot scan out Vulkan-allocated memory | fine; GBM is the fallback |
| "TEST_ONLY modeset refused" for some steps, then "accepted" | the refused request | a property the driver will not take (e.g. a colour reset); limen dropped it | report the request line |
| "the driver refused every tested configuration" | the requests | format, modifier or plane setup unacceptable | try `--drm-allocator gbm`, `--drm-format xrgb8888` |
| black screen, flips go on, `last-frame.png` correct | | KMS scans out something other than what Vulkan wrote: memory not visible to the display engine (ownership, caches, layout) | `--drm-allocator gbm`; `--drm-no-fence` |
| garbage, tiles, stripes; `last-frame.png` correct | | the plane reads the buffer with another layout (modifier or stride mismatch) | `--drm-allocator gbm` |
| red and blue swapped | | wrong channel order for the format | `--drm-format xrgb8888`; report the format line |
| first frame, then frozen; "no page-flip event" warnings | | flip events not delivered for these commits | the watchdog keeps going at ~1 frame/s; report |
| "flip with IN_FENCE_FD failed ... without fences" | | the plane refused the sync file | fine; CPU waits from then on |
| frozen picture, CPU at 100 %, no frames | | a GPU hang, or waiting on a fence that never signals | `pkill -KILL limen`; `--drm-no-fence`; `kernel.log` (Xid errors) |
| no keyboard or mouse | "libinput cannot ..." | the session could not open input devices | `loginctl` session state; `limen.log` |
| Ctrl+Alt+F2 does nothing | | keyboard not reaching limen | Ctrl+Alt+Backspace, the timeout, or ssh |
| niri shows nothing after switching back | | niri did not re-modeset | switch VT once more; niri's log |

## Running it later

```
limen --backend drm [--drm-connector HDMI-A-1] [--drm-mode 1920x1080@60] [--drm-format auto|8bit|...] \
      [--drm-allocator vulkan|gbm] [--drm-no-fence] [--drm-vrr] [--no-tap] [--natural-scroll]
```

from a console login, with the usual `--socket`, `--wm-socket` and `--fallback-placement`. `victi-session`'s launcher passes `--backend drm`.
