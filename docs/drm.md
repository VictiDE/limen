# limen on DRM/KMS

`limen --backend drm` runs a real session on a virtual terminal: limen is the DRM master, drives every connected monitor (one output per connector, each with its own CRTC) with atomic KMS commits, renders with its own wgpu pipeline into images it allocated itself, and takes input from libinput. This document describes the design, what has been proven without a display, and the procedure for the first run on the display, which needs a person at the machine.

Code: `src/backend/drm/`. Test: `tests/scenarios/scanout.rs`. First-run script: `tools/drm-first-run.sh`.

## Design

### The problem

wgpu presents to window systems, not to KMS. limen therefore allocates the images KMS scans out, wraps them as wgpu textures, renders into them with the ordinary pipeline (compose and materials into the linear `Rgba16Float` working image, then the present pass), and hands them to KMS as framebuffers.

### Pieces

| File | What |
|---|---|
| `mod.rs` | `DrmBackend`: session, card, the outputs (one `DrmOutput` per connector), frames, page flips, VT switches, hotplug, input |
| `assign.rs` | which CRTC drives which connector (pure) |
| `gpu.rs` | the Vulkan adapter that drives the card (`VK_EXT_physical_device_drm` nodes = the card's `st_rdev`), raw `ash` handles of the wgpu device |
| `alloc.rs` | scan-out images: Vulkan-allocated (main path) or GBM-allocated (fallback), wrapped for wgpu; ownership barriers |
| `sync.rs` | sync files for `IN_FENCE_FD` from a `SYNC_FD` semaphore; `SYNC_IOC_FILE_INFO`, poll |
| `kms.rs` | reading connectors, CRTCs, planes, properties, `IN_FORMATS`; `ADDFB2`; atomic commits; mode blobs |
| `atomic.rs` | atomic requests built from a property table (pure) |
| `formats.rs` | DRM fourcc to wgpu/Vulkan format, `IN_FORMATS` parsing, modifier intersection, format choice (pure) |
| `mode.rs` | mode choice (pure) |
| `swapchain.rs` | three buffers: free, drawing, queued, on screen; buffer age (pure) |
| `clock.rs` | frame clock from page-flip timestamps: stamps it does not believe, variable refresh (pure) |
| `session.rs` | when an output may draw and commit: session, connector, power, flip in flight, failures (pure; one per output) |
| `hotplug.rs` | connector readings compared, the per-connector plan: add, remove, replace, remodeset; `non-desktop` connectors (VR headsets) skipped (pure) |
| `handover.rs` | taking a pipe over in the mode another master left, and leaving the last frame at exit (pure) |
| `gamma.rs` | night-light gamma ramps: how a CRTC takes them (`GAMMA_LUT`, legacy), the LUT blob, `GAMMA_LUT` in the output's commits (the request part pure) |
| `input.rs` | libinput events into `InputEvent`, the lid switch, the backend's own keys, device settings |
| `edid.rs` | make, model and serial number from a monitor's EDID |
| `probe.rs` | `limen --drm-probe` |
| `readback.rs` | scan-out images back to RGBA (tests, `--screenshot-on-exit`) |

### Start

1. libseat (smithay's `LibSeatSession`; logind where seatd is not running, as on the test machine) opens a session on the seat of the console limen was started from. Without one (ssh, a terminal inside another compositor whose session already has a controller) limen exits with a message.
2. The card: `--drm-device`, else the seat's primary GPU from udev. Opened through the session (logind hands out the fd and makes limen master while the VT is active). Atomic and universal planes are required.
3. The GPU: the Vulkan device whose `VK_EXT_physical_device_drm` primary or render node is the card's, opened by `GpuDevice::from_adapter` (the same path as the headless device, through `hal::vulkan::Adapter::open_with_callback`, with `VK_KHR_external_semaphore_fd` and `VK_EXT_queue_family_foreign` added when present).
4. KMS state is read (connectors force-probed), with each connector's EDID and `non-desktop` property (a connector with it, a VR headset, never becomes an output: `hotplug::ConnectorState::usable`) (`edid.rs`: make as the PNP manufacturer ID, model from the product-name descriptor or the product code, serial from the serial descriptor or the numeric serial). Every connected connector with modes gets an output (with `--drm-connector NAME`, only that one; limen exits if it has no monitor), named after its connector (`DP-1`); the window manager gets that name and the EDID's make, model and serial (`limen_output_v1.name`, `identity`), and `limen.toml`'s `[[output]]` entries match on them. CRTCs are assigned (see [Several outputs](#several-outputs)). Each CRTC's primary plane: the one already on it first, else a free one that can serve the fewest CRTCs. The mode: `--drm-mode`, else the output's `limen.toml` `[[output]] mode` (the backend gets the entries, `DrmOptions::outputs`, and matches them by connector name and EDID identity as the compositor does), else the preferred mode at its highest refresh rate, else the largest, fastest progressive mode. Of the modes of the asked size, the one whose refresh rate computed from its timings is closest to the asked one is taken (`mode.rs`; several timings may share a size and a nominal rate), and `mode chosen` logs the request and every rate of that size. The entry's VRR applies from the start too. The compositor applies the same settings right after and that changes nothing, so the first modeset is already the configured mode; `wlr-output-management` and later edits of `limen.toml` may set another (`set_mode`). limen exits if no output can be driven at all.
5. Format: the plane's `IN_FORMATS` intersected with the modifiers Vulkan can render and export (`VkDrmFormatModifierPropertiesListEXT` with `COLOR_ATTACHMENT | TRANSFER_SRC`, then `vkGetPhysicalDeviceImageFormatProperties2` with `VkPhysicalDeviceImageDrmFormatModifierInfoEXT` and `DMA_BUF` external info, `EXPORTABLE`). Order with `--drm-format auto`: `XBGR2101010`, `XRGB2101010`, `XRGB8888`, `XBGR8888`, `ARGB8888`, `ABGR8888`; `8bit` skips the first two. `XRGB2101010` has no wgpu format: it is rendered as `Rgb10a2Unorm` and the present pass swaps red and blue (`OutputEncoding::swap_rb`).
6. Buffers: three images per output (`BUFFERS`), each registered with `ADDFB2` (with modifiers). Allocators in order: Vulkan, then GBM (`--drm-allocator` picks one).
7. The `TEST_ONLY` ladder, per output (needs master, so only while the session is active): for each format choice (the preferred one, then 8 bits) and each allocator, a `TEST_ONLY | ALLOW_MODESET` commit of the full modeset; refused, then without resetting colour state; refused, then touching only the pipe. The pipes of the outputs already set up are spared in every rung, so the kernel checks the new pipe together with them (bandwidth, shared clocks). The first configuration the driver accepts is used. If none is accepted, the first that allocated is tried anyway and the refusals are logged.
8. The outputs get their `wl_output` globals when the compositor lays them out (`Limen::outputs_changed`, `set_enabled`), as headless outputs do.

### A frame

Everything here happens per output: each has its own idle callback, swapchain, commits and flip events.

1. A change asks every output for a frame. An output with no flip pending draws as late as its measured frame time allows (`clock::RenderBudget`: the slowest of the last 32 frames, from the start of drawing until the GPU was done — the frame's sync file's signal time from `SYNC_IOC_FILE_INFO`, or the end of the CPU wait without fences, never the page flip; a frame without a GPU time, an unchanged one or a cursor-only commit is no sample (`pump::account_flip`) — plus a margin that doubles when a frame misses the vblank it was drawn for, up to half the refresh interval, and shrinks by 1/32 per frame that makes it, down to 1.5 ms): a timer at the predicted vblank minus that. Until 8 frames are measured, or when the budget does not fit before the next vblank, it draws at once (an idle callback), as before; `--drm-draw-at-once` always does. At 240 Hz (4.17 ms) a frame of the desktop takes well under a millisecond on the RTX 4060 (`docs/performance.md`), so it starts about 2.5 ms before the vblank. Otherwise its flip's completion asks again.
2. A free buffer is acquired; if KMS had it (released earlier), an acquire barrier moves it from `VK_QUEUE_FAMILY_FOREIGN_EXT` in `GENERAL` back to wgpu's queue in `COLOR_ATTACHMENT_OPTIMAL`.
3. `Limen::output_due(&output)` renders that output into it with `render_frame`, as headless: only what changed, and the present pass writes what this buffer misses since it was last drawn (its age, from the swapchain; three buffers). Unchanged: the buffer goes back.
4. A release barrier hands it to the foreign queue family in `GENERAL`; both in one submission, with the exportable semaphore added to its signal list (`hal::vulkan::Queue::add_signal_semaphore`). After the submit the semaphore is exported as a sync file (`vkGetSemaphoreFdKHR`, `SYNC_FD`). Staging and submitting happen under the device's submission lock (`GpuDevice::submission_lock`, held by every submission limen makes): wgpu-hal gives a staged semaphore to the next submission on the queue, whichever thread makes it (`SyncFdExporter::submit`).
5. The commit, one atomic request for this output's CRTC: a full modeset (`ALLOW_MODESET | NONBLOCK | PAGE_FLIP_EVENT`: it does not block the loop, its completion is a page-flip event like a flip's) when one is needed, else a flip (`NONBLOCK | PAGE_FLIP_EVENT`): the plane's `FB_ID`, `SRC_*`, `CRTC_*` and `IN_FENCE_FD`, and `VRR_ENABLED` when variable refresh was switched since. Without a sync file (`--drm-no-fence`, no `VK_KHR_external_semaphore_fd`, no `IN_FENCE_FD` property, or the driver refused a fence once) limen waits for the GPU on the CPU first. A commit refused with a fence and taken without one makes the fences rest for 120 commits (twice as many each time it happens again, at most 7680) and a resume tries them at once (`pump::Fences`); refused both ways (EACCES around a VT switch), it says nothing about fences.
6. The page-flip event (`CLOCK_MONOTONIC`, vblank sequence) names its CRTC; it goes to the output that CRTC drives. Its stamp is checked first (`clock::check_stamp`): zero, from another clock, after the moment it was read, or not after the previous presentation, and the time it was read stands in, marked estimated (see [Timestamps](#timestamps)). It moves the buffer on screen, frees the previous one, feeds that output's frame clock and answers its presentation feedback (`Vsync | HwClock | HwCompletion`, `HwClock` only for a stamp it believed; the measured refresh interval, or with `VRR_ENABLED` the mode's as variable). An event less than half a refresh after the previous one does not start the next frame before a refresh after the previous one (`pump::early_flip_wait`). If no event comes within a second, that output's watchdog goes on without it and logs it; the image that was on the screen is then held, not freed, until a later flip, and an event stamped before the pending commit was made is taken for the late event of an earlier commit. Only a page-flip event shows a frame to the session lock (`pump::Presentation`): `locked` waits for one, never for the watchdog.

A modeset also turns off what limen does not drive: connectors and CRTCs no output uses, every plane that is not an output's primary plane (the previous master's cursor plane), and resets the degamma LUT, colour matrix, HDR metadata, colorspace, plane rotation and alpha of its own pipe if the previous master changed them; the gamma LUT gets the output's night-light ramp, or none ([Gamma ramps](#gamma-ramps-night-light)). The pipes of the other outputs are spared (below).

### Several outputs

limen drives every connected monitor at once, each as its own output in the compositor's layout (`src/output/`, `docs/architecture.md`). Mirroring (one CRTC, or one picture, on several connectors) and cloning are not done: every connector limen drives has a CRTC and a picture of its own.

#### What each output has

| Piece | Per output |
|---|---|
| identity | the connector's name (`HDMI-A-1`), make, model and serial from its EDID; a smithay `Output` and, while it is driven and enabled, a `wl_output` global |
| pipe | a CRTC, that CRTC's primary plane, a mode blob |
| buffers | a swapchain of three scan-out images with framebuffers, format and allocator chosen and tested for this pipe |
| state machine | an `OutputMachine` (`session.rs`): session, connected, power, modeset needed, flip in flight, frame wanted, failures |
| frame clock | a `FrameClock` (`clock.rs`) fed by this CRTC's flip events |
| renderer state | an `OutputRenderState` (damage, glass backdrops) |
| commits | commit and flip counters, the flip watchdog, the pending presentation feedback, the idle callback that draws it |
| settings | the mode asked for, variable refresh asked for, enabled, DPMS power |

`Backend::outputs()` lists the driven outputs and the disabled ones (heads that can be enabled again), in the device's connector order (the order of the layout). A connector that waits for a CRTC is not listed: the layout has no area that nothing can show.

#### CRTC assignment

`assign.rs`, `assign_crtcs`: a pure function of each wanted connector's possible CRTCs (from its encoders), the CRTC limen drives it with (if any) and the CRTC driving it in the KMS state now (another master's or the firmware's).

1. A connector limen already drives keeps its CRTC. A driven output is never moved to make room for another monitor: that would black out a working screen for a modeset.
2. Which other connectors get a CRTC: in the device's connector order, each takes a free CRTC it can use; when none is free, connectors placed earlier in the same round (never driven ones) move to other CRTCs they can use if that frees one (augmenting paths). So as many monitors as possible are driven, and a connector earlier in the order is never left out for a later one.
3. Where those go: each on the CRTC driving it now if that is free (the routing found stays), the rest on the first free CRTC they can use.
4. Connectors left without a CRTC (more monitors than CRTCs, or the free CRTCs cannot reach them) are not driven. limen logs a warning, `describe()` lists them under `without_crtc` with the reason, and they get a CRTC when one frees up: a monitor unplugged or an output disabled runs the assignment again.

Disabled outputs take part in no assignment: disabling one turns its pipe off and frees its CRTC, which a waiting connector may then take; enabling it runs the assignment again (it waits if nothing is free).

#### Hotplug

A udev change event of the card (and every resume) re-reads the connectors (`rescan`), without forcing a probe of each (that blocked the loop for hundreds of milliseconds at every VT switch; the kernel probed them when it sent the change, and changes made while switched away came as udev changes too; only the start force-probes, `kms::probe_on`). `hotplug::plan` compares the new reading with the old one, for the connectors limen has outputs for, and gives one action per connector; every other output is left alone:

| Connector | Action |
|---|---|
| connected with modes, no output yet (and named by `--drm-connector`, if given) | `Add`: a new output; a CRTC if one is free |
| gone, disconnected, or connected without modes | `Remove`: its pipe is turned off (`build_disable`, if limen is master), its buffers freed, its global removed; the output leaves `outputs()` |
| still connected, another EDID identity (another monitor on the same port) | `Replace`: removed and added, so the new monitor's `[[output]]` settings apply. An EDID that could not be read once is not another monitor |
| same monitor, other modes | `Remodeset`: that output only chooses its mode again (its request kept), new buffers if the size changed, a modeset with its next frame |

Removals come first, so their CRTCs are free for the additions; then the assignment runs. Then `Limen::outputs_changed()` applies every output's settings and lays the outputs out again (outputs joining and leaving, windows moved by the window manager, the pointer kept inside the layout). An unplugged monitor plugged in again is a new `Output` with the same name. A pipe turned off while its flip is in flight has that flip's event drained, so the next output on that CRTC does not take it for its own.

#### Modesets spare the other pipes

`build_modeset(table, objects, pipe, others, ...)` gets the pipes of the other driven outputs. With `disable_others`, it turns off every connector, CRTC and plane that is not in `pipe` or `others`; the other outputs' connectors, CRTCs and primary planes are left untouched, so setting up one monitor does not black out the others. Only where one of their connectors or planes sits on this pipe's CRTC (state another master left, seen after a VT switch) is it detached: here a CRTC drives one connector and one primary plane, and that output's own modeset routes it back. Flips touch the plane of one pipe (and its CRTC's `VRR_ENABLED`). Every commit is one atomic request for one CRTC; flips are `NONBLOCK` per output, so a slow output never holds back another.

#### Clocks and motion

Each output's frame clock learns its CRTC's real refresh interval from its flip events. `Backend::presentation_time(&output)` is that output's next vblank, predicted from its last flip (`FrameClock::next_vblank` at `CLOCK_MONOTONIC` now), moved into motion time (the backend's `now()`, time since start) by `clock::rebase`; before the first flip, and for an output limen does not know, it is `now()`. The compositor samples motion at that time (`Limen::output_due`), so a 144 Hz output and a 60 Hz one each show motion at their own vblanks.

#### Mode, enable, VRR, DPMS

| Call | What it does |
|---|---|
| `modes(&output)` | the connector's modes, one per size and refresh rate, progressive ones only (interlaced ones only if there are no others) |
| `set_mode(&output, request)` | `Preferred`: the default choice (`mode.rs`); `Size`: that size, closest refresh rate or the fastest. A size the connector lacks is an error, and the mode stays. Same size, other timing: a new mode blob; another size: new buffers (and a new test). The modeset comes with the next frame. Returns whether the mode changed |
| `set_enabled(display, handle, &output, on)` | off: the pipe goes off, the CRTC is freed, the global removed; on: a CRTC again if one is free, and a global |
| `set_vrr(&output, on)` | `None` if the connector is not `vrr_capable`; else `Some(on)`, and `VRR_ENABLED` follows from the output's next commit: in a flip if the tested modeset controls it, else at the next modeset. `--drm-vrr` keeps it on for every capable output. `vrr = "fullscreen"` calls it before every frame with whether a full-screen window is on the output. The frame clock follows the CRTC's value at each flip ([Variable refresh](#variable-refresh)) |
| `vrr_capable(&output)` | the connector's `vrr_capable` property |
| `set_power(&output, on)` | DPMS of that output: off commits `ACTIVE=0` with its plane off once no flip is in flight (the screen is then black: covered for the lock); on is a modeset with a frame drawn in full. `crate::output::power` calls it ([Power](#power-the-lid-and-variable-refresh)) |

#### Command line

- `--drm-connector NAME` means "drive only this connector". limen exits at start if it has no monitor (and says which connectors have one); later, other monitors coming and going are ignored, and this one is driven whenever it is connected.
- `--drm-mode WxH[@HZ]` is a pin of every output's mode (a command-line value wins over `limen.toml`; `wlr-output-management` may still change it while limen runs). An output without a mode of that size takes its default mode at start and logs that it cannot take the pinned one.
- `--drm-vrr` turns variable refresh on for every capable output.

#### Limits

- No mirroring or cloning: one connector per CRTC, one picture per output.
- Monitors beyond the CRTCs (or beyond what the encoders can route) stay off until a CRTC is free; limen never takes a CRTC from a driven output.
- Only primary planes are used, one per CRTC; a CRTC whose primary planes all serve other outputs cannot drive anything.
- A pipe can only be turned off while limen is master: an output disabled or unplugged while switched away goes off with the next modeset of another output (it is no longer spared), or stays as the other master left it.

### Gamma ramps (night light)

`gamma.rs`, for `wlr-gamma-control` (`protocol/gamma.rs`; what the ramp does to the picture and why it is not applied twice: [color.md](color.md#night-light-gamma-ramps-after-the-encoding)).

- **How a CRTC takes a ramp.** `GAMMA_LUT` (a blob property) where the CRTC has it and a `GAMMA_LUT_SIZE` of 2 to 65536: the ramp size the client is told. Else legacy gamma (`DRM_IOCTL_MODE_SETGAMMA`, the CRTC's `gamma_size`), only then. Else none: the control `failed`s. niri also falls back to a `CTM` approximation (for Asahi); limen does not. `--drm-probe` prints each CRTC's way (`gamma: GAMMA_LUT of N entries` or `legacy gamma of N entries`).
- **A new ramp.** Its `drm_color_lut` blob is made at once (`DRM_IOCTL_MODE_CREATEPROPBLOB`) and, while limen is master, tested with a `TEST_ONLY` commit of `GAMMA_LUT` alone, without `ALLOW_MODESET`: a driver that would need a modeset for it refuses, and the control `failed`s (no modeset per gamma step; `gammastep` changes the ramp every few seconds while it fades). The blob then goes to the KMS state with the output's next commit, not in a property set of its own: the output's damage is reset, so its next frame is drawn in full and its flip carries `GAMMA_LUT` (`atomic::AtomicRequest` from `build_flip`, then `gamma::set_gamma_lut`). Direct scan-out waits meanwhile (its flips do not carry it). The previous blob is destroyed when the new one is made (the kernel keeps a blob as long as a CRTC state refers to it). Legacy gamma is set at once.
- **Every modeset keeps it.** `build_modeset`'s colour reset used to write `GAMMA_LUT = 0`; the output's ramp is now written after it (`gamma::set_gamma_lut`, which leaves `atomic.rs` alone), on every path: the first modeset, taking a pipe over, a resume after a VT switch or suspend (another master's `GAMMA_LUT` is replaced, as before), a new mode, DPMS on, a new GPU device, a failed commit's retry. The `TEST_ONLY` ladder tests its first rung with the ramp; if the driver takes only a rung without the colour state, the output has no ramp size and its control `failed`s (no commit ever carries the ramp then). Flips carry `GAMMA_LUT` only where the tested modeset resets colour state.
- **While switched away** nothing is tested or committed: a ramp set then is kept and goes out with the resume's modeset (legacy gamma is set again at every resume, to the ramp or the identity, since another master may have changed it).
- **The ramp goes** when its control goes: the blob is destroyed, and the next commit sets `GAMMA_LUT = 0` (legacy: the identity at once). An output unplugged, disabled or replaced (another monitor on the port: a new `Output`) `failed`s its control after the dispatch; a monitor with new modes (`Remodeset`) keeps its output and its ramp; an output that gets another CRTC keeps the control only if the new CRTC has the same size.
- `describe()` (the debug socket's `state`, `backend.gamma`) has per output the way, the size, whether a ramp is set and whether it waits for a commit (`pending`).

Proven on made-up property tables (`gamma::tests`: the CRTC's way and size, the blob's layout, the ioctl number, a modeset's colour reset writing the ramp and still clearing another master's LUT, the ramp kept through flips, DPMS off and on, a VT switch whose other master changed `GAMMA_LUT`, a new mode, a new ramp and none carried by flips that touch only the pipe) and through the headless software path (`tests/clients/gamma.rs`); not on a display: see the [checklist](#checklist-for-the-next-supervised-run-gamma-2026-11-30).

### Session, VT switches, hotplug, power

- Ctrl+Alt+F1..F12 switch VTs (`Session::change_vt`), Ctrl+Alt+Backspace stops limen. They are matched on evdev codes in the backend's libinput callback (`BackendKeys`), before xkb, key bindings, input holds, grabs, shortcut inhibitors and the lock, and never reach clients; they need no focus and no keymap. One exception: while the session is locked Ctrl+Alt+Backspace is ignored (stopping limen would end the lock and, from a console login, hand the VT to the user's shell); VT switching works while locked.
- Switched away (`PauseSession`): limen is no longer master; no commits on any output; libinput is suspended (logind has revoked the input fds; libinput closes them); the seat gets releases for every key held (their releases would never come); every flip in flight is forgotten; every tested configuration is forgotten.
- Back (`ActivateSession`): stale DRM events are drained, libinput resumes (every device opened anew through the session) and its device events are read at once, KMS state is re-read and the connectors are followed as on hotplug (monitors may have changed while away), each output's buffers are tested again before its modeset (`TEST_ONLY`, rebuilt if refused), the damage is reset and every output gets a full frame with a full modeset (which restarts its frame clock and the flip watchdog). Keys the seat still holds are released (no stuck modifiers).
- A second pause or a second activation without the other between changes nothing (a flip in flight stays in flight).
- A udev change of the card is read in an idle callback, after every other event of the same dispatch: on hardware the change comes together with the pause, which is then handled first. Several changes are read once; a resume reads the connectors itself.
- Started before its VT is active (`session opened ... active=false`): the outputs are made but nothing is committed and no input device is opened; everything happens with the first activation.
- Stopping: SIGINT, SIGTERM and SIGHUP stop the event loop (in kiosk mode they go to the kiosk program, and limen stops when it exits); nothing in a paused session waits for a flip or the GPU, so limen exits at once. What the monitors show then: see [Hand-over between compositors](#hand-over-between-compositors).
- Hotplug: see [Hotplug](#hotplug).
- Commit failures, per output: retried with a modeset and a fresh test, by a timer one refresh after the failure, doubling up to a second, for as long as commits fail (`pump::retry_delay`); a still desktop is not left with the old picture. After three in a row the pipe is turned off meanwhile (black, not the session's picture; it counts as covered for the lock). A rebuild of the buffers that fails keeps the old pipe. The other outputs go on.
- Paused: what was on the screen or queued is held, not freed, until limen's first flip after the resume.

### Input

libinput through smithay (`LibinputInputBackend`, devices opened through the session by `input::SessionInterface`, which notes what failed). When libinput may hold devices is `input::InputSeat` (pure, tested against a fake libinput): the seat is assigned at the first activation, never while the session is inactive (logind hands out revoked fds then, libinput adds none, and `libinput_resume` of a context that was never suspended does nothing); suspended at every pause, resumed at every activation. libinput queues the device events of `udev_assign_seat`, `suspend` and `resume` without making its fd readable, so the backend reads them itself right after (`SeatDevices::pump`); otherwise they wait for the first key press. If the seat has no device 3 s after an activation (`DEVICE_CHECK_DELAY`), limen logs `NO INPUT DEVICE` with the reason (which device could not be opened through the session and the errno, devices handed out revoked, no event devices); it keeps running. `describe()` has the seat's state under `input`. Keys, relative and absolute pointer motion, buttons and scrolling become the `InputEvent`s tests inject (`Limen::inject`), so the seat sees one input path. Relative motion is moved and kept inside the layout by the compositor. An absolute pointer device (a tablet, a virtual machine's pointer) spans the bounding box of the whole layout (`Scene::layout_bounds`), clamped to the nearest point an output shows; a touch screen is mapped onto the primary output (`Scene::primary_output`), since limen cannot yet tell which monitor it belongs to. After a pointer move the outputs that showed the cursor or show it now repaint. The cursor itself is drawn by the compositor into each output's frames. Touchpads: tap to click on (`--no-tap`), natural scrolling off (`--natural-scroll`). The keymap is xkbcommon's default, which honours `XKB_DEFAULT_LAYOUT` and friends.

### Hooks left open

- VRR: `VRR_ENABLED` is set per output (settings, `wlr-output-management`, `--drm-vrr`, `vrr = "fullscreen"` on demand) where the connector says `vrr_capable`, and the frame clock paces by it ([Variable refresh](#variable-refresh)). Not done: cursor-only frames under VRR (below), per-window VRR (needs a window-manager request).
- HDR: `render::Transfer` has only sRGB; PQ goes there, with `HDR_OUTPUT_METADATA` and `Colorspace` (already reset by every modeset). What it takes, and what the G40B can show: [color.md](color.md).
- Direct scan-out (`--drm-direct-scanout`) and the cursor plane (`--drm-cursor-plane`): written and tested against made-up property tables (`planes.rs`), off by default until the first-run check below passes. Overlay planes: not used. Without the cursor plane the present pass lays the cursor over the frame; moving it re-presents where it was and is, without composing.
- Mirroring, cloning, and mapping a touch screen to its own monitor: not done (see [Limits](#limits)).
- The cursor is laid over each frame by the present pass (`src/cursor.rs`, `render/frame.rs`): the client's cursor surface or shape, from the xcursor theme (a built-in arrow without one); with `--drm-cursor-plane`, the same picture drawn into the cursor plane's image.

### Hand-over between compositors

The login screen (`victi-greeter` in a kiosk-mode limen) hands the monitors to the session's limen and gets them back at logout. Until now limen's exit removed its framebuffers (`RMFB`), which turns their planes off: the monitor went dark (or showed the text console) until the next compositor's first modeset, and that modeset made the monitor resynchronize once more. `handover.rs`:

- **Leaving the last frame** (`--drm-keep-frame-on-exit`, on by default with `--kiosk`, off with `--drm-blank-on-exit`): at exit, while limen is master, the framebuffer each primary plane shows is closed with `DRM_IOCTL_MODE_CLOSEFB` (Linux 6.9) instead of removed. The kernel keeps a closed framebuffer on its plane (and the GEM objects and memory behind it) until the next master's commit replaces it, and nothing turns the CRTC off, so the last frame stays on the screen past limen's exit. Every other framebuffer (the swapchain's other images, direct scan-out buffers, the cursor plane's) is removed as before, and so the cursor plane goes off. Where the kernel has no `CLOSEFB` (`ENOTTY`/`EINVAL`) the framebuffer is removed and limen logs that the monitor goes dark: the old behaviour. Not done while switched away (limen is not master; logind's VT switch already handed the screen over).
- **Taking the pipe over** (always): at start limen reads, besides the properties, the mode each CRTC shows now (`DRM_IOCTL_MODE_GETCRTC`). When an output's CRTC already drives its connector (`CRTC_ID`), is active and shows a mode with exactly the timings limen chose (clock, sizes, sync and totals, flags; names, types and the rounded refresh rate aside), the first commit is a modeset request without `MODE_ID`, `ACTIVE` and the connector's `CRTC_ID` (`ModesetOptions::keep_mode`): only the plane (`FB_ID`, the rectangles, `IN_FENCE_FD`), the other planes and CRTCs turned off as in any modeset, the colour state reset where it is not already. With nothing that needs a modeset, the driver flips to limen's first frame without resynchronizing the monitor. It still carries `ALLOW_MODESET` (the driver decides; a property limen changes may need one, a colour reset for instance). If it is refused, the full modeset follows. Later modesets (a VT switch back, a new mode) are full ones; the CRTC's mode is recorded as limen's after each.
- The two together: greeter on 1920x1080 at 240 Hz, session in the same mode: the greeter's last frame stays until the session's first frame replaces it, with no blank and no resynchronization. A session in another mode does one modeset, from the greeter's frame.

Proven only against made-up property tables (`handover::tests`, `atomic::tests::a_kept_mode_touches_neither_mode_nor_routing`) and the ioctl number against the kernel's header (`kms::tests::closefb_is_the_kernels_ioctl`; `0xc00864d0` on the test machine's headers). Kernel 7.3.6 on the test machine has `CLOSEFB`; whether nvidia-drm keeps a closed framebuffer's memory scanned out after the process that imported it is gone is for the supervised run below.

## Power, the lid and variable refresh

`src/output/power.rs` (policy, every backend), `src/protocol/output_power.rs` (the protocol), here `set_power`, `clock.rs`, `pump.rs`, `input.rs` and `hotplug.rs`. niri was studied for what it does here; every rule below is limen's own code, written from niri's behaviour (no niri code was copied).

### Power

- **Off.** `wlr-output-power-management-unstable-v1` (`zwlr_output_power_manager_v1`, hidden from sandboxed clients) and the debug socket's `power off [OUTPUT]` power outputs off. The lock daemon (`victi-lock --daemon`) does it after `[lock] monitors_off_after` seconds without input (`shell.toml`, 600 by default, counted from the last input like `idle_after`), through an `ext-idle-notify-v1` notification of its own, so idle inhibitors (a playing video: `zwp_idle_inhibit_v1` on a drawn surface, the portal's `Inhibit`) keep the monitors on; a key binding can run `wlopm --off '*'`. On DRM one commit per output turns its CRTC and planes off (`build_power_off`), made once no flip is in flight; the output stays in the layout with its global, its windows and its layer and lock surfaces, and the window manager hears nothing. Nothing is drawn for it; its surfaces' frame callbacks come from the once-a-second sweep (`protocol::frame_callbacks`), as for a hidden window, so nothing piles up for the wake.
- **On.** Any input that shows a person (a key or button pressed, pointer motion, scrolling, a touch, a gesture begun; never a release) powers every output limen powered off on again, then goes where it would have gone: the waking key is typed (into the lock's field while locked), as on niri and sway. The session becoming active again (a VT switch back) powers them on too. Power on is a modeset with a frame drawn in full (`set_power(true)`: `needs_modeset`, damage reset); each output's clock and budget start again with it.
- **Asleep.** Once every output is off, an output that joins (plugged in, or a monitor that disconnects itself when powered off and comes back) starts off; input wakes it with the others (niri's rule for monitors that replug on power-off).
- **The lock.** A powered-off output counts as covered once its power-off commit is made (`pump::Presentation::blanked`: the screen is black), so `locked` comes for a lock asked while the monitors are off; its first frame after power-on is drawn from the scene then, a lock frame while locked: no frame of the desktop shows on wake. `tests/lock`: `monitors_off_while_locked_wake_to_the_lock`, `a_lock_while_the_monitors_are_off_is_confirmed_and_wakes_to_the_lock` (headless; every frame recorded and checked).
- **Night light across it.** Power off leaves the CRTC's `GAMMA_LUT` alone (`build_power_off` touches only `ACTIVE`, the connector and the planes) and keeps the output's gamma control: its ramp size does not change. The power-on modeset is a modeset like any other and writes the output's ramp ([Gamma ramps](#gamma-ramps-night-light)); a ramp set while the output is off is tested on the inactive CRTC and goes out with that modeset. `gamma::tests::power_off_and_on_keep_the_ramp` (property tables), `clients::gamma::a_ramp_stays_across_power_off_and_on` (headless software path). The lid disabling a panel takes it out of the layout: its gamma control `failed`s, as for any output disabled.
- **Debug state.** `power`: each output `on`/`off`, `asleep`, `lid`, `offs`, `wakes`, `controls`; per DRM output `power`.

### The lid

libinput's lid switch (`input::translate_switch`, `Translated::Lid`) goes to `Limen::lid_switch`. While the lid is closed and another monitor (not a panel) is enabled by its settings, the panels (`eDP-*`, `LVDS*`, `DSI-*`) are disabled: they leave the layout, their CRTC is freed, the window manager moves their windows. Opening the lid, or the last other monitor going, enables them again. With no other monitor the lid is left to logind (suspend by default; logind ignores the lid while docked, which is when limen acts). `LIMEN_LID_KEEP_PANEL=1` keeps the panel on whatever the lid does (no `limen.toml` key: there is no natural place for it there yet). libinput reports a lid that is closed when its device is added. No window-manager hook: that needs a protocol event (`limen_seat_v1.switch_toggled(switch, state)` or a binding kind), left for the 5th revision. Tested headless (`tests/scenarios/power.rs`, outputs named `eDP-1`, `HDMI-A-1`; the debug socket's `switch lid closed|open` under `LIMEN_TEST_HOOKS=1`) and the translation by unit test; no lid on the test machine.

### Variable refresh

With `VRR_ENABLED` on the CRTC (the frame clock is told the CRTC's value at each flip, `FrameClock::set_vrr`):

- A frame asked for a whole mode interval or more after the last flip is drawn at once and shown when it is ready; it aims at no vblank (`FrameClock::aim`), so it neither counts as missed nor makes the render budget's margin grow, and motion is sampled at now. Within the interval the next refresh is the last flip plus the mode's interval (the fastest the monitor goes), and the frame is drawn late for it as with a fixed rate. So content slower than the monitor (a game at 90 fps on 144 Hz) is shown at its own pace, and nothing is ever shown faster than the mode's rate (`pump::tests::variable_refresh_follows_the_content_and_never_outruns_the_monitor`).
- The interval is the mode's, never measured (flips follow the content then); `missed_vblanks` does not count.
- An unchanged frame's successor waits an interval (no busy loop while nothing changes).
- Presentation feedback says `Refresh::Variable(mode interval)`: smithay sends that to `wp_presentation` version 2 clients and 0 to version 1 clients, as the protocol asks.
- `vrr = "fullscreen"`: on while a full-screen window (the state its client committed) is mostly on the output, off on the desktop, where changing refresh rates make some panels flicker. `VRR_ENABLED` is in a flip only when it changes (`pump::tests::on_demand_vrr_goes_into_flips_only_when_it_changes`).
- Not done: cursor-only frames under VRR still flip at the pointer's rate up to the mode's (the composed cursor makes every pointer move a frame; niri skips them under VRR by a debug flag, which freezes the cursor until the content draws). With a cursor plane (the work branch) cursor-only commits could be held for the next content frame; left for after that lands. A minimum refresh against low-framerate flicker is the driver's (LFC) and not limen's. Per-window VRR needs a window-manager request.

### Timestamps

`clock::check_stamp`: a page-flip stamp that is zero (NVIDIA's proprietary driver reports realtime stamps that niri turns into zero), from another clock (`CLOCK_REALTIME` is decades ahead of `CLOCK_MONOTONIC`), more than 2 ms after the moment the event was read, or not after the previous presentation is replaced by the read time and marked estimated; so is the stamp of an event that came less than half a refresh after the previous one. An estimated stamp keeps the clock's phase going but measures no interval, and its feedback has no `HwClock` flag; an unchanged frame's feedback reports the last presentation only when its stamp was believed. Predictions stay after now and at most one interval ahead whatever came before (`clock::tests::bad_stamps_never_make_predictions_leave_the_next_interval`, `a_driver_with_only_zero_stamps_still_paces_frames`). `LIMEN_DRM_ZERO_STAMPS=1` takes every stamp as zero, to try the fallback on a display. `describe()`: `estimated_stamps`, `early_flips` per output.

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
| pure logic | unit tests | mode choice, refresh from timings, `IN_FORMATS` parse (including >64 formats), modifier intersection and format choice, atomic modeset/flip/power-off/disable requests against a fake property table (including turning off a previous master's planes and CRTCs, colour reset, missing `IN_FENCE_FD`), swapchain rotation and ages, frame clock (measured refresh, missed vblanks, wrap of the 32-bit counter, prediction, deadline), session machine (VT switch with a late flip event, start inactive, hotplug while away with the udev event before or after the resume, power off during a flip, giving up after failures, a second activation keeping the flip in flight, repeated switches with a flip in flight), input seat against a fake libinput (devices at once when active, nothing opened while inactive, pause/resume rounds, a failed assign retried, the no-device reasons), the `[[output]]` mode as the first one (240 Hz exactly among 239.757 and 240.000), hotplug diff, VT keys, primary plane choice, pixel decoding |
| several outputs: CRTC assignment | `assign::tests` | every monitor gets a CRTC in connector order; the routing found is kept where it costs nobody a CRTC; a driven output is never moved, even for an earlier connector that could only use its CRTC; more monitors than CRTCs leaves the last ones out, and an unplug gives the freed CRTC to the one that waited while the other driven one keeps its own; CRTCs that only some connectors can use: earlier placements move (also along a chain of three) so that all are driven; two connectors limited to one CRTC: the first wins |
| several outputs: hotplug plan | `hotplug::tests` | an output per usable connector at start, or only the `--drm-connector` one; unplugging one of two removes only it; plugging one in adds only it; same monitor with other modes: `Remodeset` of that output only; other EDID on the same port: `Replace`; an unread EDID is not another monitor; a connector with no modes or vanished (MST) is removed; removals come before additions |
| several outputs: modesets spare the others | `atomic::tests` | a modeset with the other output's pipe in `others` leaves its connector, CRTC (`ACTIVE`, `MODE_ID`, `VRR_ENABLED`) and primary plane untouched and still turns off what no output drives (a third CRTC, both cursor planes); applied to the table, the other output's modeset then touches only its own three objects; another output's connector or primary plane left on our CRTC is detached, but not by the last rung of the ladder; a flip touches one plane, plus `VRR_ENABLED` of its own CRTC only when the asked value differs |
| power, lid, VRR pacing, stamps, non-desktop | `output::power::tests`, `tests/scenarios/power.rs`, `tests/lock` (power), `tests/clients/output_power.rs`, `clock::tests`, `pump::tests`, `hotplug::tests`, `kms::tests`, `input::tests` | outputs powered off keep their place and draw nothing, every kind of waking input wakes them and a release does not, outputs joining while asleep start off, a locked session wakes to the lock (no session pixel in any recorded frame), a lock asked while dark is confirmed; the protocol's controls follow every change and fail with their output, sandboxed clients do not see it; the lid disables the panel only with another monitor; VRR shows late frames at once and never outruns the mode, `VRR_ENABLED` only in flips that change it; bad stamps (zero, realtime, future, backwards, equal) never move predictions out of the next interval; a VR headset is no output |
| several outputs: modes, primary planes, clocks | `mode::tests`, `kms::tests`, `clock::tests` | the compositor's `ModeRequest` maps to the same choice as `--drm-mode` (and back); offered modes are one per size and rate, progressive; a primary plane serving another output is not taken, and a plane that can serve several CRTCs is left for the others; a predicted vblank in `CLOCK_MONOTONIC` becomes the right motion time, for two outputs at 100 and 60 Hz with their own last flips, never before now |
| `--backend drm` fails safely without a seat | run over ssh | "cannot open a seat session (... Function not implemented)", exit 1, nothing opened |

Not proven, and why:

- Without a display (as written before the first runs; see [What the real runs proved](#what-the-real-runs-proved-2026-11-29) for what they settled): `ADDFB2` on the card, the plane's real `IN_FORMATS`, `IN_FENCE_FD` presence, any `TEST_ONLY` or real commit, page-flip events, VT switching, hotplug, libinput: the card node cannot be opened by the test account (EACCES), and commits need master, which must not be taken on a desktop in use. The probe does the non-master part (`ADDFB2`/`RMFB` included) when run as the desktop user (step 0 below).
- Several monitors on real hardware: the test machine has one monitor (sysfs: `card0-HDMI-A-1` connected; `DP-1`, `DP-2`, `DP-3` disconnected), and the probe as the test account cannot read the connectors' possible CRTCs. The CRTC assignment, the per-connector hotplug plan and the sparing modesets are proven only on made-up tables; flips of two CRTCs in flight at once, two outputs' modesets after each other on one driver, and hotplug with a second monitor need a person at the machine ([First run with several monitors](#first-run-with-several-monitors)).
- GBM mapping (`gbm_bo_map`) of NVIDIA block-linear buffers fails (EAGAIN, EEXIST, ENOENT): not a readback path on NVIDIA; the second Vulkan device is.
- No Vulkan validation layers are installed on the host, so the barriers and the hal wrapping were not run under validation.

## What the real runs proved (2026-11-29)

The test machine: RTX 4060, NVIDIA 620.73.04, one monitor (Samsung Odyssey G40B on HDMI-A-1), from tty3. Picture confirmed by a person in each run; all with Vulkan-allocated buffers (`0x0300000000606014`) and `IN_FENCE_FD`.

| Run | What | Result |
|---|---|---|
| 1 (`~/limen-run-1`) | `--drm-format xrgb8888` | XR24, 1920x1080 at 60 Hz; TEST_ONLY accepted at the first rung; one modeset, flips for 30 s, `last-frame.png` right |
| 2 (`~/limen-run-2`) | defaults | 10-bit XB30 at 60 Hz |
| 3 (`~/limen-run-3`) | `--drm-mode 1920x1080@240` | 10-bit XB30 at 240 Hz (the 239.757 Hz timing, clock 565220) |
| session (`~/victi-drm-session`) | the full session: limen, metator, victi-shell (bar, launcher, notifications), xwayland-satellite, `[[output]] mode = "1920x1080@240"` | everything came up; the bar reported 240 Hz; one VT switch away and back (10:52:09 to 10:52:11.9) re-tested and re-modeset the output (`TEST_ONLY modeset accepted`, a modeset at 240 Hz) and got the input devices back |
| display manager | the VictiDE session chosen in SDDM and logged into | the session came up (recorded in `victi-session/docs/session.md` and its manual) |

What these runs found, fixed since:

- Input: devices came 3 to 8 s late (or not at all in 30 s in run 3), and a start a second before the VT was active (`active=false`) left limen without any input device for the whole run, Ctrl+Alt+Fn included. See [Input](#input).
- The first modeset used the preferred 60 Hz mode before `limen.toml`'s 240 Hz came with a second `TEST_ONLY` ([Start](#start), step 4).
- The udev change of the card came in the same dispatch as the pause and was handled while limen still thought it was master.
- `Unable to become drm master, assuming unprivileged mode` in every log: smithay's `DrmDeviceFd::new` on the render node opened for explicit sync; silenced at that call.
- At exit, `Failed to signal syncobj release point: invalid input parameter`: the syncobj device (held only weakly by smithay's timelines) went before the clients' buffers; it is now kept until the display is gone.

Still unproven on hardware: VT switching with the new input and session code (and several switches in a row, a switch during a pending flip, a monitor changed while away), a start on an inactive VT with the new code, the `NO INPUT DEVICE` report, several monitors, direct scan-out and the cursor plane (written on the work branch, behind flags; see the first-run check below), drawing frames late, VRR.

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
- the HDMI-A-1 modes and `<- chosen`, and `would be driven by CRTC N with primary plane P` under each connected connector;
- under "What --backend drm would drive", one `output ... -> CRTC ... -> primary plane ...` line per monitor, and no "not driven" line;
- the primary plane's formats, `IN_FENCE_FD true`, and `common modifiers` non-empty;
- `ADDFB2 on the card: ok` for `Vulkan` and for `Gbm`. A `FAILED` with errno 22 for Vulkan only means nvidia-drm refuses Vulkan-allocated memory for scan-out; limen then uses GBM by itself.

### 1. The first run, from a text console

1. Ctrl+Alt+F3 (a free VT). Log in as the desktop user.
2. Run:
   ```
   /tmp/limen-drm/drm-first-run.sh ~/limen-run-1 --drm-format xrgb8888
   ```
   The script writes the probe, starts limen on DRM for 30 s (`LIMEN_SECONDS`) with a test pattern window and a glass window over it (`--fallback-placement`), then limen stops by itself and the console comes back. Move the mouse: the cursor follows. The first run uses 8 bits, the most common scan-out path.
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
| no keyboard or mouse | `NO INPUT DEVICE ...` 3 s after `session active`, with the reason | the session could not open input devices | the reason; `loginctl session-status`; `limen.log` |
| Ctrl+Alt+F2 does nothing | | keyboard not reaching limen | Ctrl+Alt+Backspace, the timeout, or ssh |
| niri shows nothing after switching back | | niri did not re-modeset | switch VT once more; niri's log |

## First run with several monitors

This extends the first run above; do it after a good single-monitor run. Connect a second monitor (DisplayPort on the test machine) while niri runs.

### 0. The probe

`/tmp/limen-drm/limen --drm-probe | tee ~/limen-probe-2.txt` inside niri, as in step 0. Look for:

- both connectors `connected`, each with `would be driven by CRTC N with primary plane P`, and the two CRTCs and the two planes different;
- under "What --backend drm would drive", one line per monitor and no "not driven" line;
- under "Scan-out buffers", `the first modeset of HDMI-A-1 would set N properties (sparing 1 other pipe(s))` and the same for the other connector.

### 1. The run

From a free VT as in step 1: `/tmp/limen-drm/drm-first-run.sh ~/limen-run-3 --drm-format xrgb8888`. Then, while it runs:

1. Both monitors light up: the first connector in the device's order is the primary output, the other is placed to its right (unless `limen.toml` says otherwise); the windows are where the fallback placement puts them, the rest shows the background. Move the mouse across the edge between the monitors: the cursor passes from one to the other where the layout puts them side by side (`limen.toml` `[[output]] position` changes that).
2. Unplug the second monitor (if the cable can be reached): the first one keeps its picture without a flicker; the log says `monitor disconnected` and `output removed`. Plug it back in: it lights up again without the first one going dark (`monitor connected`, `output configured`, `output added`).
3. Ctrl+Alt+F2 to niri and back to limen's VT: both monitors come back.

Then `limen.log` should show, per monitor: `monitor connected`, `output configured` with its own `crtc` and `plane`, a `TEST_ONLY modeset accepted` for each CRTC, and one `modeset` line per output whose request does not turn off the other output's CRTC (no `<other CRTC>.ACTIVE=0` in it). Also collect `limen debug NAME state` (NAME: limen's socket name; its `backend` member is `describe()`) while it runs if possible: `outputs` with two entries, `without_crtc` empty, `commits` and `flips` growing on both.

To check that a monitor without a CRTC is handled: `--drm-connector HDMI-A-1` drives only that one; the log has one `output configured`, and the other monitor stays dark.

### How it can fail with several monitors

| Symptom | Log | Meaning | Next |
|---|---|---|---|
| one monitor lights up, the other stays dark | `no free CRTC can drive this connector` | the free CRTCs cannot reach that connector (encoder limits) | report the probe's possible CRTCs; `describe()` `without_crtc` |
| one monitor stays dark | `cannot drive it: ...` | no buffers or no primary plane for that pipe | the error text; `--drm-allocator gbm` |
| the first monitor goes dark when the second is set up | a `modeset` request with the first CRTC's `ACTIVE=0` | a pipe limen drives was not spared | report the request line (a bug) |
| the first monitor flickers when the second is set up, then both run | | the driver re-trains links or shares a clock between CRTCs on a modeset | harmless; report |
| `TEST_ONLY modeset refused` only for the second CRTC, all rungs | the refused request | the two pipes together exceed what the hardware does (bandwidth, clocks) | try a smaller mode on one: `limen.toml` `[[output]] mode`; report |
| one monitor freezes, the other runs | `no page-flip event` for one output | flip events of that CRTC lost | the watchdog keeps it going at ~1 frame/s; report |
| `commit failed` repeatedly on one output, then it stops | | that pipe's commits are refused | it stops after three; a VT switch retries; report the requests |
| after unplugging, the remaining monitor goes dark | `turning the pipe off` warning | the disable commit touched more than its pipe | report the log |
| motion stutters on one monitor of two with different refresh rates | | presentation-time sampling or flip routing wrong | report `describe()` `refresh_interval_us` of both |

## First run of direct scan-out, the cursor plane and late frames

Neither direct scan-out nor the cursor plane has been on a display; late frames are on by default but were not either. From a text console, as in the first run above, with a full-screen opaque dmabuf client (`stub-client --dmabuf --window v=000000` placed full-screen by the window manager, or mpv with `--vo=gpu-next --gpu-api=vulkan --fs`), `RUST_LOG=limen::backend::drm=debug`:

1. **Late frames.** `limen --backend drm` alone, the pointer moved for 30 s. Check: no `frame missed vblanks` traces beyond the first frames; the debug socket's `state` (`backend.outputs[]`) shows `missed_vblanks` and `late_frames_missed` staying put and `render_budget_us` around 1500 to 3000; the picture keeps up with the pointer at 240 Hz. If frames miss: `--drm-draw-at-once` gives the old behaviour; collect the log for the budget.
2. **Cursor plane.** Add `--drm-cursor-plane`. Check: `cursor plane` logged with the plane id and size (NVIDIA: 256x256), `cursor_plane` in `state`; the arrow and a client's cursor surface look as before (the antialiased edge may differ by a level or two: the plane blends encoded values), at the pointer's position exactly (compare with a screenshot from `--debug-socket`, which composes the cursor), on both sides of a seam with two monitors; moving the pointer over an idle desktop draws no frames (`frames` in `state` stays, commits go on). Failure modes: no plane found (no `ARGB8888` linear cursor plane: the software cursor stays), `cursor plane commit` errors (EINVAL: the plane wants another size or modifier; collect the log).
3. **Direct scan-out.** Add `--drm-direct-scanout`, start the full-screen client and keep the pointer still or hidden. Check: no `refuses the client's buffer` lines once full-screen, `direct_scanout: true` in `state`; GPU use near zero (`nvidia-smi`) while the client updates; the picture right, without tearing or stale frames; moving the pointer (without the cursor plane) or opening a popup switches back to composition at once without a glitch; `wl_buffer.release` comes for every buffer once a later frame is on the screen (the client does not run out of buffers). Failure modes: `TEST_ONLY` refused (format, modifier or size the plane does not take: composition goes on, nothing to fix unless it is the client's usual buffer), a frame with a stale or black picture (the fence: the client's commit is held until its buffer is ready, so none is passed; report it), flicker when switching (the next composed frame is painted in full; report it).

Until all three pass, keep the two flags off in `victi-session`.

## The next supervised run: a checklist

For a person at the machine (as in the first run: from a free VT, niri on tty2, the binaries of the fixes work built with `cargo build --release`). Each step names what to collect.

1. **Kiosk mode on DRM.** `limen --backend drm --kiosk -- stub-client --window kiosk=3060c0 --duration 20; echo $?` from a free VT. Check: the window fills the monitor without a window manager, the pointer moves over it, keys typed reach it (`key` lines in limen's stdout, which the stub client shares), and after 20 s limen exits with status 0 and the console comes back. Again with `sh -c 'trap "exit 42" TERM; stub-client --window kiosk=3060c0'` and `pkill -TERM -x limen` from ssh: status 42. Then the greeter: `limen --backend drm --kiosk -- victi-greeter …` (its README's wrapper), a login, a logout.
2. **Keeping the last frame.** With step 1's first command: when limen exits the console must *not* come back at once; the window's colour stays (`the last frame stays on the monitor (CLOSEFB)` in the log) until logind switches the VT to text mode — note what shows and for how long. Then `--drm-blank-on-exit`: dark at once, as before. A `DRM_IOCTL_MODE_CLOSEFB` warning means the kernel or nvidia-drm refuses it: report the errno.
3. **Taking the pipe over.** Run step 1 twice in a row from one shell: `limen … --kiosk -- stub-client … --duration 5; limen --backend drm --fallback-placement & sleep 10; kill %1`. The second limen must log `the monitor shows this mode already: taking the pipe over without a modeset` and `taking the pipe over`, and the monitor must not resynchronize (no black flash, no "HDMI" OSD) between the first limen's last frame and the second's first. Then with `--drm-mode 1920x1080@60` for the second: one modeset, from the first's frame. A refusal (`taking the pipe over was refused`) followed by a modeset is acceptable; report the request line.
4. **Greeter to session and back** (with greetd and the VictiDE session): the login screen's frame stays until the session's bar appears; at logout the session's frame stays until the login screen's. Note anything else that shows (the console, black) and for how long.
5. **Late frame scheduling** (unproven since the work branch): as in [First run of direct scan-out, the cursor plane and late frames](#first-run-of-direct-scan-out-the-cursor-plane-and-late-frames), step 1.
6. **VT switching with the new input handling**: Ctrl+Alt+F2 to niri and back, five times, once during a window drag; keys and pointer must work after each return (`NO INPUT DEVICE` must not appear), no stuck modifiers.
7. **Start on an inactive VT**: start limen with `sleep 3; limen …` and switch away within the 3 s; switch back: the outputs come up and input works (`session opened ... active=false`, then a full modeset on activation).
8. **Direct scan-out** and 9. **the cursor plane**: steps 3 and 2 of the section above, now with the cursor drawn by the present pass (the screen's cursor is no longer composed into the frame; with the cursor plane it is not drawn at all into the frame).
10. **Touchpad gestures** (if a touchpad is attached): metator with a gesture binding, or `limen debug NAME state` while swiping: `gesture` shows the held binding; libinput's unaccelerated deltas reach `update`.

## Checklist for the next supervised run (correctness fixes, 2026-11-29)

The correctness fixes on the DRM side are proven only with the fake display of `backend/drm/pump.rs`, property tables (`atomic::tests`), the swapchain's states and, for the sync-file signal time and the cursor modifier, the RTX 4060 without a display. On a display, from a text console, `RUST_LOG=limen::backend::drm=debug,limen=info`, the debug socket's `state` at hand:

1. **Late frames.** 30 s of pointer motion at 240 Hz: `render_budget_us` settles at a few milliseconds (not ≥ one refresh, as before), `late_frames_missed` stays put. With `--drm-no-fence`: the same, from the CPU wait.
2. **Fences around VT switches.** 20 VT switches with something animating: `fence_refusals` may grow, but `fences` is `true` again after a few seconds and after every resume; no `waiting on the CPU` for good.
3. **Commit failures.** Hard to make on purpose; if a `commit failed` appears (a resume modeset), the output must come back without input within a second or so, and after three failures the screen goes black (`blanked: true`) instead of keeping a picture. Lock the session (`victi-lock`) right after a VT switch: `session locked` is logged only after a flip of the locked frame.
4. **The flip watchdog.** Normally silent. If `no page-flip event` is logged, the next frames must not tear.
5. **Pause with a flip in flight.** Switch VTs while animating, come back: no tearing in the first frame.
6. **Cursor plane.** `--drm-cursor-plane` on the RTX 4060 now says `no cursor plane: this GPU cannot render and export a LINEAR cursor image` and keeps the composed cursor (tested without a display); on a driver that can, `cursor plane` as before. Turning an output off (`wlr-randr --off`) with the cursor plane on must not fail with EINVAL (the plane is detached now).
7. **Screenshot.** `limen debug NAME screenshot` during an animation: right picture, and the next frames right.
8. **Direct scan-out.** With a full-screen client scanned out, turn the output off and on, and unplug it: the client gets its buffers back, nothing is logged about framebuffers.
9. **A lost device.** Not to be provoked on a machine in use. If a GPU reset happens (an Xid in `dmesg`): `the GPU device is lost; making a new one` then `the GPU device was replaced`, every output with a modeset, clients carry on.

## Checklist for the next supervised run (2026-11-29)

Changes of the fixes work on the DRM side, proven only by unit tests (`atomic::tests::modesets_do_not_block_the_loop`, `planes::tests::a_cursor_picture_is_swapped_in_once_the_gpu_drew_it`) and by reading. From a text console as before, `RUST_LOG=limen::backend::drm=debug,limen=info`:

1. **Modesets that do not block.** The first modeset at start, a `--drm-mode` change through `wlr-randr`, and the resume modeset after a VT switch: each must still show the frame (no `commit failed`, in particular no `EBUSY`), and the `modeset` line must be followed by a page flip (`flips` in `state` growing). With two monitors: changing the mode of one must not make the other stutter (its `missed_vblanks` stays).
2. **Rescans without a forced probe.** Five VT switches away and back: the time from `session active` to the first `TEST_ONLY modeset accepted` (275 ms in the first session run) should drop to a few milliseconds. Unplug the monitor's cable while switched away and plug it back (or plug a second one in): limen must still see it after the switch back (`monitor connected`/`output added`), as before. A monitor plugged in while limen runs: `monitor connected` within a second.
3. **The cursor plane's images.** Only on a GPU that can render and export a LINEAR ARGB8888 cursor image (the RTX 4060 cannot: `no cursor plane` is logged and the composed cursor is used; nothing to check there). With `--drm-cursor-plane` on such a GPU, an animated cursor (a busy spinner from a GTK program loading): it animates, never shows a half-drawn or stale image for more than a frame, and the frame times (`render_budget_us`) do not grow with it.
4. **Lock and state file.** `limen --features` lists `launcher-fd`; under the session launcher, lock the session and `cat "$XDG_RUNTIME_DIR"/wayland-*.state` (or the `LIMEN_STATE_FILE=` path from limen's output): `locked`; after the unlock `unlocked`.

## Checklist for the next supervised run (nestfix, 2026-11-30)

Frames that show no change are paced now (`Backend::frame_unchanged`, `pump::unchanged_wait`): the next frame of an output waits for the vblank the unchanged one was drawn for. Before, the DRM backend drew unchanged frame after unchanged frame until that vblank (all sampled at the same predicted time, so all unchanged; an output that never flips has no render budget, and it did that all the time), and since motion that shows nothing for 30 frames ends (`motion::unseen`), a motion could end after its first frame: a timed motion whose start moves less than a pixel a frame (ease-in), or, with two monitors, any motion on one while the other showed nothing of it. The count is also per output now, and an output that does not present (powered off, unplugged, the session switched away) has no say. Proven on the headless backend (`tests/scenarios/outputs.rs`: `another_outputs_frames_do_not_end_a_motion_shown_here`, `a_motion_goes_on_when_another_output_stops_presenting`) and in the nested backend (`frames_follow_each_host_window`), not on a display. From a text console, `RUST_LOG=limen::backend::drm=debug,limen=info`, the debug socket's `state` at hand (`motion`: `ended_unseen`, `unchanged_frames`):

1. **One monitor, a slow start.** A window moved by the window manager under a long timed motion with an ease-in curve (metator's motion settings, or the test window manager of `tests/support`): it must move all the way, visibly (`ended_unseen` stays put), and limen's CPU use while it moves must stay at about a frame's work per refresh (`top`: not a whole core).
2. **Two monitors, motion on one.** A window moving on the first monitor while the second shows nothing that changes: the motion runs to its end on the first (`ended_unseen` stays put), and `unchanged_frames` grows by at most the second monitor's refresh rate per second.
3. **A monitor unplugged mid-animation.** Unplug the second monitor's cable while a window moves on the first: the motion goes on to its end there.
4. **A monitor going to sleep mid-animation.** Since the work branch limen powers monitors off itself (`[lock] monitors_off_after`, `wlopm --off HDMI-A-1`): a powered-off monitor makes no frames (`frames` in `state` stays) and a motion on the other one goes on to its end (`ended_unseen` stays put). A monitor's own power saving (limen still driving it) keeps its output presenting.

## Checklist for the next supervised run (power, 2026-11-30)

The work branch is proven on the headless backend, property tables and a fake vblank source only. On the test machine from a text console (or the full session through the display manager), `RUST_LOG=limen::backend::drm=debug,limen=info`, `limen debug NAME state` at hand, both monitors connected (the G40B on HDMI-A-1 and the second one on DP):

1. **Power off and wake, both monitors.** `limen debug NAME power off`: both monitors go dark and say "no signal" or sleep within their own delay; `state` has `power.outputs` both `off`, `backend.outputs[].power` `off`, `frames` steady, `commits` steady. Move the mouse: both light up within a second or two (a modeset each), the desktop as it was, windows where they were; `wakes` grows. The same with a key press: the key reaches the focused window. Then `wlopm --off '*'` (if installed) and `wlopm --off DP-1`: only that one; the mouse wakes it.
2. **Idle.** In the session with `[lock] idle_after = 60`, `monitors_off_after = 90`: after a minute the lock, after 90 s dark; a key: the lock at once, **never a flash of the desktop** (watch the first frame closely; film it at 240 Hz if possible). With `monitors_off_after = 30`: dark first, the lock asked while dark (`session locked` in the log without a wake), then a key shows the lock. A video playing in a browser or mpv (full-screen and windowed, visible): the monitors stay on past both timeouts.
3. **HDMI/DP wake quirks.** Note how long each monitor takes to show a picture after the wake, and whether it shows its OSD ("HDMI", input source). A monitor that disconnects itself on power-off (look for `monitor disconnected` right after `powered off`) must stay dark (`it joined while the monitors are off`), not wake itself, and come back with the mouse. Some monitors fall back to another input after a long sleep: note it.
4. **VT switch while dark.** Power off, Ctrl+Alt+F2 to niri, back: both monitors light up with the session (`the session is active again`).
5. **Variable refresh** (the G40B: check `vrr_capable` in `--drm-probe`). `[[output]] vrr = "on"`, a game or `vkcube --present_mode 0` limited to 90 fps: `vrr.enabled` true; the monitor's OSD shows the refresh following the content (about 90 Hz); no stutter. `vrr = "fullscreen"`: `vrr.enabled` false on the desktop, true with the game full-screen, false again when it leaves full-screen. Flicker on the desktop with `vrr = "on"`: report.
6. **Timestamps.** `estimated_stamps` and `early_flips` stay 0 on the RTX 4060 (they count what the driver gets wrong). Once with `LIMEN_DRM_ZERO_STAMPS=1`: frames keep pace (`missed_vblanks`, `render_budget_us` as without it), no stutter at 240 Hz; the warning is logged once.
7. **No laptop** at hand: the lid stays unproven on hardware (`lid` in `state` is `null` without a switch device).

## Checklist for the next supervised run (gamma, 2026-11-30)

Night light (`wlr-gamma-control`, branch of work) has not been on a display. What is known about NVIDIA from the driver's own documents on the test machine (620.73.04): the changelog of 545.23.06 says "Added support for the CTM, DEGAMMA_LUT, and GAMMA_LUT DRM-KMS CRTC properties. These are used by features such as the "Night Light" feature in GNOME", and the README's Wayland known issues say "The nvidia-drm module does support the DEGAMMA_LUT, CTM, and GAMMA_LUT CRTC properties". Not said anywhere: `GAMMA_LUT_SIZE` (the X driver's RandR ramp is "always 1024 entries" on GF119 and newer, a hint only), whether a `GAMMA_LUT` change is taken in a flip without `ALLOW_MODESET`, and whether the plane colour pipelines (`color_pipeline=Y` on the test machine, Linux 6.19+) change anything for a CRTC LUT (limen never sets `COLOR_PIPELINE`, so the planes stay in bypass). No `wlsunset` or `gammastep` is installed; `stub-client --gamma R,G,B` makes the same kind of ramp (each channel's encoded value scaled). From a text console, `RUST_LOG=limen::backend::drm=debug,limen=info`, the debug socket's `state` at hand:

1. **The probe** (inside niri, safe): `limen --drm-probe | grep -B2 'gamma:'`: the `gamma:` line of the CRTC driving HDMI-A-1 (the probe's "would be driven by CRTC N" line says which). Expected `GAMMA_LUT of N entries`; note N (and the blob niri has there now, if niri runs a night light).
2. **A warm ramp.** limen on DRM, then `stub-client --gamma 1,0.8,0.6` (from ssh with `WAYLAND_DISPLAY` set to limen's socket). Check: the screen turns warm at once, without the monitor resynchronizing (no black flash, no OSD); the stub client prints `gamma-size HDMI-A-1 N` and `gamma-set HDMI-A-1`; `state` has `gamma: [{output, size: N, ramp: true}]` and `backend.gamma[0].pending: false` after the next frame. If the control `failed`s: the log's `gamma control failed: the driver refuses GAMMA_LUT without a modeset: ...` (report the errno: then NVIDIA wants a modeset per change, and night light needs another design) or `takes no gamma ramps` (report the probe line).
3. **It goes with the client.** Ctrl+C the stub client: normal colours at once. Start it again with `--gamma 0.5,0.5,0.5`: everything half as bright (encoded), then stop it.
4. **Kept through modesets.** With the warm ramp on: `wlr-randr --output HDMI-A-1 --mode 1920x1080@60` and back to 240 Hz: warm after each modeset (the `modeset` log line lists `<crtc>.GAMMA_LUT=<blob>`); Ctrl+Alt+F2 to niri and back: warm again (and niri's own night light, if on, is not left behind on limen's VT); three switches in a row.
5. **Screenshots are not tinted.** `limen debug NAME screenshot /tmp/s.png` and `grim` while warm: normal colours (the display applies the ramp after scan-out).
6. **8 and 10 bits.** With `--drm-format 8bit` and with the default (10-bit `XB30`): the warm ramp looks the same; a grey gradient (`stub-client --window g=000000 --pattern showcase` or any gradient) shows no new banding at 120 Hz (10-bit link) under `--gamma 0.5,0.5,0.5`.
7. **A black ramp.** `stub-client --gamma 0,0,0`: the screen goes black (accepted; logged `a gamma ramp of zeros`); Ctrl+C from ssh, or Ctrl+Alt+F2 and back after killing it: the picture returns. Then lock the session with a ramp on (`victi-lock`): the lock screen is warm too (the ramp stays), unlocking works as before.
8. **DPMS** (the work branch calls `set_power`): `limen debug NAME power off`, then a key, with the ramp on: warm again after the power-on modeset (its log line lists `<crtc>.GAMMA_LUT=<blob>`); the same while locked. A ramp set while the monitors are dark goes out with the power-on modeset.
9. **A second monitor** (if one is attached): a ramp on each (`--gamma-output`), each on its own CRTC; unplugging one `failed`s only its control (`gamma-failed` from the stub client); plugging it back gives a new output: a new stub client sets a ramp there.

## Running it later

```
limen --backend drm [--drm-connector HDMI-A-1] [--drm-mode 1920x1080@60] [--drm-format auto|8bit|...] \
      [--drm-allocator vulkan|gbm] [--drm-no-fence] [--drm-vrr] [--drm-draw-at-once] \
      [--drm-direct-scanout] [--drm-cursor-plane] [--drm-keep-frame-on-exit | --drm-blank-on-exit] \
      [--no-tap] [--natural-scroll] [--kiosk -- COMMAND...]
```

from a console login, with the usual `--socket`, `--wm-socket` and `--fallback-placement`. `victi-session`'s launcher passes `--backend drm`. Without `--drm-connector` every connected monitor is driven; per-monitor settings go in `limen.toml` `[[output]]` entries (matched by connector name or EDID identity) or come from `wlr-output-management` tools.
