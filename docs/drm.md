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
| `cursor.rs` | the cursor plane: two CPU-filled buffers (dumb, else GBM `CURSOR \| WRITE`), which buffer a picture goes into, when a cursor-only commit is made (pending flips, VRR), refusals ([The cursor plane](#the-cursor-plane)) |
| `sync.rs` | sync files for `IN_FENCE_FD` from a `SYNC_FD` semaphore; `SYNC_IOC_FILE_INFO`, poll |
| `kms.rs` | reading connectors, CRTCs, planes, properties, `IN_FORMATS`; `ADDFB2`; atomic commits; mode blobs |
| `atomic.rs` | atomic requests built from a property table (pure) |
| `formats.rs` | DRM fourcc to wgpu/Vulkan format, `IN_FORMATS` parsing, modifier intersection, format choice (pure) |
| `mode.rs` | mode choice (pure) |
| `swapchain.rs` | three buffers: free, drawing, queued, on screen; buffer age (pure) |
| `clock.rs` | frame clock from page-flip timestamps (pure) |
| `session.rs` | when an output may draw and commit: session, connector, power, flip in flight, failures (pure; one per output) |
| `hotplug.rs` | connector readings compared, the per-connector plan: add, remove, replace, remodeset (pure) |
| `handover.rs` | taking a pipe over in the mode another master left, and leaving the last frame at exit (pure) |
| `input.rs` | libinput events into `InputEvent`, the backend's own keys, device settings |
| `edid.rs` | make, model and serial number from a monitor's EDID |
| `probe.rs` | `limen --drm-probe` |
| `readback.rs` | scan-out images back to RGBA (tests, `--screenshot-on-exit`) |

### Start

1. libseat (smithay's `LibSeatSession`; logind where seatd is not running, as on the test machine) opens a session on the seat of the console limen was started from. Without one (ssh, a terminal inside another compositor whose session already has a controller) limen exits with a message.
2. The card: `--drm-device`, else the seat's primary GPU from udev. Opened through the session (logind hands out the fd and makes limen master while the VT is active). Atomic and universal planes are required.
3. The GPU: the Vulkan device whose `VK_EXT_physical_device_drm` primary or render node is the card's, opened by `GpuDevice::from_adapter` (the same path as the headless device, through `hal::vulkan::Adapter::open_with_callback`, with `VK_KHR_external_semaphore_fd` and `VK_EXT_queue_family_foreign` added when present).
4. KMS state is read (connectors force-probed), with each connector's EDID (`edid.rs`: make as the PNP manufacturer ID, model from the product-name descriptor or the product code, serial from the serial descriptor or the numeric serial). Every connected connector with modes gets an output (with `--drm-connector NAME`, only that one; limen exits if it has no monitor), named after its connector (`DP-1`); the window manager gets that name and the EDID's make, model and serial (`limen_output_v1.name`, `identity`), and `limen.toml`'s `[[output]]` entries match on them. CRTCs are assigned (see [Several outputs](#several-outputs)). Each CRTC's primary plane: the one already on it first, else a free one that can serve the fewest CRTCs. The mode: `--drm-mode`, else the output's `limen.toml` `[[output]] mode` (the backend gets the entries, `DrmOptions::outputs`, and matches them by connector name and EDID identity as the compositor does), else the preferred mode at its highest refresh rate, else the largest, fastest progressive mode. Of the modes of the asked size, the one whose refresh rate computed from its timings is closest to the asked one is taken (`mode.rs`; several timings may share a size and a nominal rate), and `mode chosen` logs the request and every rate of that size. The entry's VRR applies from the start too. The compositor applies the same settings right after and that changes nothing, so the first modeset is already the configured mode; `wlr-output-management` and later edits of `limen.toml` may set another (`set_mode`). limen exits if no output can be driven at all.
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
6. The page-flip event (`CLOCK_MONOTONIC`, vblank sequence) names its CRTC; it goes to the output that CRTC drives. It moves the buffer on screen, frees the previous one, feeds that output's frame clock and answers its presentation feedback (`Vsync | HwClock | HwCompletion`, the measured refresh interval). If no event comes within a second, that output's watchdog goes on without it and logs it; the image that was on the screen is then held, not freed, until a later flip, and an event stamped before the pending commit was made is taken for the late event of an earlier commit. Only a page-flip event shows a frame to the session lock (`pump::Presentation`): `locked` waits for one, never for the watchdog.

A modeset also turns off what limen does not drive: connectors and CRTCs no output uses, every plane that is not an output's primary plane (the previous master's cursor plane), and resets gamma/degamma LUTs, colour matrix, HDR metadata, colorspace, plane rotation and alpha of its own pipe if the previous master changed them. The pipes of the other outputs are spared (below).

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
| `set_vrr(&output, on)` | `None` if the connector is not `vrr_capable`; else `Some(on)`, and `VRR_ENABLED` follows from the output's next commit: in a flip if the tested modeset controls it, else at the next modeset. `--drm-vrr` keeps it on for every capable output |
| `vrr_capable(&output)` | the connector's `vrr_capable` property |
| `set_power(&output, on)` | DPMS of that output: off commits `ACTIVE=0` with its plane off; on is a modeset. Nothing calls it yet (a hook for idle and power settings) |

#### Command line

- `--drm-connector NAME` means "drive only this connector". limen exits at start if it has no monitor (and says which connectors have one); later, other monitors coming and going are ignored, and this one is driven whenever it is connected.
- `--drm-mode WxH[@HZ]` is a pin of every output's mode (a command-line value wins over `limen.toml`; `wlr-output-management` may still change it while limen runs). An output without a mode of that size takes its default mode at start and logs that it cannot take the pinned one.
- `--drm-vrr` turns variable refresh on for every capable output.

#### Limits

- No mirroring or cloning: one connector per CRTC, one picture per output.
- Monitors beyond the CRTCs (or beyond what the encoders can route) stay off until a CRTC is free; limen never takes a CRTC from a driven output.
- Only primary planes are used, one per CRTC; a CRTC whose primary planes all serve other outputs cannot drive anything.
- A pipe can only be turned off while limen is master: an output disabled or unplugged while switched away goes off with the next modeset of another output (it is no longer spared), or stays as the other master left it.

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

libinput through smithay (`LibinputInputBackend`, devices opened through the session by `input::SessionInterface`, which notes what failed). When libinput may hold devices is `input::InputSeat` (pure, tested against a fake libinput): the seat is assigned at the first activation, never while the session is inactive (logind hands out revoked fds then, libinput adds none, and `libinput_resume` of a context that was never suspended does nothing); suspended at every pause, resumed at every activation. libinput queues the device events of `udev_assign_seat`, `suspend` and `resume` without making its fd readable, so the backend reads them itself right after (`SeatDevices::pump`); otherwise they wait for the first key press. If the seat has no device 3 s after an activation (`DEVICE_CHECK_DELAY`), limen logs `NO INPUT DEVICE` with the reason (which device could not be opened through the session and the errno, devices handed out revoked, no event devices); it keeps running. `describe()` has the seat's state under `input`. Keys, relative and absolute pointer motion, buttons and scrolling become the `InputEvent`s tests inject (`Limen::inject`), so the seat sees one input path. Relative motion is moved and kept inside the layout by the compositor. An absolute pointer device (a tablet, a virtual machine's pointer) spans the bounding box of the whole layout (`Scene::layout_bounds`), clamped to the nearest point an output shows; a touch screen is mapped onto the primary output (`Scene::primary_output`), since limen cannot yet tell which monitor it belongs to. After a pointer move the outputs that showed the cursor or show it now repaint; with the cursor on the CRTC's cursor plane nothing repaints, the plane moves ([The cursor plane](#the-cursor-plane)). Touchpads: tap to click on (`--no-tap`), natural scrolling off (`--natural-scroll`). The keymap is xkbcommon's default, which honours `XKB_DEFAULT_LAYOUT` and friends.

### Hooks left open

- VRR: `VRR_ENABLED` is set per output (settings, `wlr-output-management`, `--drm-vrr`) where the connector says `vrr_capable`; the frame clock does not schedule for it yet.
- HDR: `render::Transfer` has only sRGB; PQ goes there, with `HDR_OUTPUT_METADATA` and `Colorspace` (already reset by every modeset). What it takes, and what the G40B can show: [color.md](color.md).
- Direct scan-out (`--drm-direct-scanout`): written and tested against made-up property tables (`planes.rs`), off by default until the first-run check below passes. Overlay planes: not used.
- The cursor plane: on by default (`LIMEN_CURSOR_PLANE=auto`), see [The cursor plane](#the-cursor-plane); not proven on a display yet. Where it cannot show the cursor, the present pass lays the cursor over the frame; moving it re-presents where it was and is, without composing.
- Mirroring, cloning, and mapping a touch screen to its own monitor: not done (see [Limits](#limits)).
- The cursor is laid over each frame by the present pass (`src/cursor.rs`, `render/frame.rs`): the client's cursor surface or shape, from the xcursor theme (a built-in arrow without one); on the cursor plane, the same picture made on the CPU (`src/cursor_plane.rs`).

### Hand-over between compositors

The login screen (`victi-greeter` in a kiosk-mode limen) hands the monitors to the session's limen and gets them back at logout. Until now limen's exit removed its framebuffers (`RMFB`), which turns their planes off: the monitor went dark (or showed the text console) until the next compositor's first modeset, and that modeset made the monitor resynchronize once more. `handover.rs`:

- **Leaving the last frame** (`--drm-keep-frame-on-exit`, on by default with `--kiosk`, off with `--drm-blank-on-exit`): at exit, while limen is master, the framebuffer each primary plane shows is closed with `DRM_IOCTL_MODE_CLOSEFB` (Linux 6.9) instead of removed. The kernel keeps a closed framebuffer on its plane (and the GEM objects and memory behind it) until the next master's commit replaces it, and nothing turns the CRTC off, so the last frame stays on the screen past limen's exit. Every other framebuffer (the swapchain's other images, direct scan-out buffers, the cursor plane's) is removed as before, and so the cursor plane goes off. Where the kernel has no `CLOSEFB` (`ENOTTY`/`EINVAL`) the framebuffer is removed and limen logs that the monitor goes dark: the old behaviour. Not done while switched away (limen is not master; logind's VT switch already handed the screen over).
- **Taking the pipe over** (always): at start limen reads, besides the properties, the mode each CRTC shows now (`DRM_IOCTL_MODE_GETCRTC`). When an output's CRTC already drives its connector (`CRTC_ID`), is active and shows a mode with exactly the timings limen chose (clock, sizes, sync and totals, flags; names, types and the rounded refresh rate aside), the first commit is a modeset request without `MODE_ID`, `ACTIVE` and the connector's `CRTC_ID` (`ModesetOptions::keep_mode`): only the plane (`FB_ID`, the rectangles, `IN_FENCE_FD`), the other planes and CRTCs turned off as in any modeset, the colour state reset where it is not already. With nothing that needs a modeset, the driver flips to limen's first frame without resynchronizing the monitor. It still carries `ALLOW_MODESET` (the driver decides; a property limen changes may need one, a colour reset for instance). If it is refused, the full modeset follows. Later modesets (a VT switch back, a new mode) are full ones; the CRTC's mode is recorded as limen's after each.
- The two together: greeter on 1920x1080 at 240 Hz, session in the same mode: the greeter's last frame stays until the session's first frame replaces it, with no blank and no resynchronization. A session in another mode does one modeset, from the greeter's frame.

Proven only against made-up property tables (`handover::tests`, `atomic::tests::a_kept_mode_touches_neither_mode_nor_routing`) and the ioctl number against the kernel's header (`kms::tests::closefb_is_the_kernels_ioctl`; `0xc00864d0` on the test machine's headers). Kernel 7.3.6 on the test machine has `CLOSEFB`; whether nvidia-drm keeps a closed framebuffer's memory scanned out after the process that imported it is gone is for the supervised run below.

## The cursor plane

Without it every pointer move is a frame: the present pass lays the cursor over the image, so each output the cursor was or is on presents again (cheap, but a frame, a flip and every visible window's frame callbacks, up to 240 times a second). With the cursor on the CRTC's cursor plane, moving it is a commit of that plane's position alone: nothing is rendered, no frame callback is sent. Code: `src/cursor_plane.rs` (the compositor's side: the picture, where it goes, which output uses the plane, motion), `backend/drm/cursor.rs` (buffers, commits), `planes.rs` (plane choice, requests). Switch: `LIMEN_CURSOR_PLANE=off|on|auto` (default `auto`; `on` warns at every fallback; `--drm-cursor-plane` means `on` when the variable is not set). Headless and nested backends compose the cursor as before (the headless backend has a made-up plane for tests only, `Limen::headless_fake_cursor_plane`).

### Design

- **Buffers: the CPU's, not Vulkan's.** The Vulkan-rendered LINEAR cursor image of before could not work on the RTX 4060 (LINEAR is not renderable and exportable there), and needed a GPU wait per new picture. Now each output with a cursor plane has two `ARGB8888` buffers filled by the CPU: a DRM dumb buffer (`CREATE_DUMB`, mapped, written; nvidia-drm documents dumb buffers as a way to present, and its fbdev uses them), else a GBM buffer made with `GBM_BO_USE_CURSOR | GBM_BO_USE_WRITE` and written with `gbm_bo_write`, each registered with `ADDFB2` without modifiers. Made on first use per CRTC, kept across VT switches and GPU losses (no GPU memory), freed with the output. `LIMEN_CURSOR_BUFFER=dumb` or `=gbm` takes only that kind (for the supervised run).
- **Which plane.** A cursor-type plane of the CRTC, not taken by another output, that lists `ARGB8888` with `LINEAR` or takes it without a modifier (`planes::cursor_plane`). Its size: the largest of its `SIZE_HINTS` (Linux 6.11; every listed size is one it takes), else `DRM_CAP_CURSOR_WIDTH`/`HEIGHT` (64x64 if unsaid; 256x256 on the RTX 4060). Source and destination are the whole buffer (cursor planes do not scale); the picture lies in its top-left corner, the rest transparent.
- **The picture** is what the composed cursor draws, made on the CPU (`cursor_plane::plane_picture`): the theme's image at the output's scale (the image nearest to size × scale, resampled bilinearly to exactly that, as the composed one is scaled), or the client's `wl_shm` cursor surface at its logical size × scale; while locked, a session client's surface is not shown (the arrow), as composed. Turned on the CPU for the output's transform (`cursor_plane::turn`, checked pixel by pixel against `output::frame_pixel`). Encoded for the output's transfer function (`cursor_plane::encode`): the values stay sRGB-encoded and premultiplied, which is what an sRGB output shows and what the display engine blends (8 or 10 bits alike; the engine widens the 8-bit cursor). A future PQ output gets `None` there: composed until a plane colour pipeline exists (`docs/color.md`).
- **Where.** The rectangle the composed cursor covers: its top-left corner rounded to the output's pixels as the frame rounds it (pointer minus hotspot; a client surface from the pointer rounded down), mapped into the mode's orientation (`output::frame_rect`). A cursor off the output hides the plane; one partly off has a negative `CRTC_X`/`CRTC_Y`.
- **Which output.** Every output decides in its own frame (`Limen::cursor_plane_frame` in `output_due`): if its plane takes the picture, the cursor is left out of that frame; otherwise the plane shows nothing and the cursor is composed. Either way the plane's state goes in the same commit as the frame, so switching between the two is one commit: never two cursors, never none. A cursor on a seam is on both outputs' planes, each at its scale.
- **Motion.** A pointer move asks for no frame while the cursor is on planes; after the dispatch (`cursor_plane_after_dispatch`) every output gets the new position, and the backend commits that plane alone. It asks for frames as before when: the pointer crossed onto another output (its cursor surface must hear which output it is on; one frame), the picture changed (a new shape, the client's new buffer: tried and committed through the frame path), an output composes the cursor (it was or will be in the frame), a drag icon follows the pointer (composed), a capture waits for a frame or a cursor session follows the pointer (they paint the cursor themselves from their own frame), or the device is lost. A hidden cursor's motion draws nothing either.
- **Commits** (`cursor::when_to_commit`): with the output's next frame if one is coming (the frame's flip carries the plane: `cursor_into` adds its properties, and only when they change); otherwise a commit of the cursor plane's properties only, `NONBLOCK | PAGE_FLIP_EVENT`. Never while another commit of the CRTC is pending: a nonblocking commit touching a CRTC whose flip is pending is refused with `EBUSY` (the kernel's `stall_checks`), and atomic commits have no asynchronous cursor update (legacy `DRM_IOCTL_MODE_CURSOR` does, but limen is atomic-only). So the latest position waits for that flip and goes then; at most one cursor commit per refresh, as smithay's (and so niri's) cursor-only frames. An `EBUSY` anyway (a flip the watchdog stopped waiting for) retries after a refresh. A cursor-only commit is not a frame: no render, no frame callback, no render-time sample, no frame count for the lock; its flip event is waited for like a frame's, and a frame asked for meanwhile waits for it (at most a refresh).
- **Writing.** A picture is written only into the buffer the plane does not show, and only when no commit of the CRTC is pending (commits are made only then); one already held by a buffer is shown from there unwritten. No fence, no GPU: the CPU's write is done before the commit.
- **VRR.** Every commit starts a refresh of a variable-refresh display, so cursor-only commits would drive its rate: a game at 60 fps would get extra refreshes between its frames whenever the mouse moves. niri has a debug switch for this (`skip-cursor-only-updates-during-vrr`: no cursor-only updates at all while VRR is on, with a cursor that freezes when nothing else draws). limen's rule (`cursor::VRR_*`): while VRR is on and frames were committed in the last 100 ms, a moved cursor waits for the next frame to carry it, at most 33 ms after the last commit; on an idle desktop it moves at once.
- **Modesets** turn off every plane no pipe holds (`build_modeset` knows primary planes only): the other outputs' cursor planes are left out of the request (`cursor::spare_cursor_planes`), so setting up one monitor does not take the cursor off another (nor touch its CRTC, which a pending flip there would make refuse the commit); the output's own cursor plane is set again in its modeset. Power off, disable and the blank after failures detach it (as before).
- **VT switches, suspend.** Paused: what the plane shows is unknown, and no timer runs. Resumed: the next modeset sets it again, and the plane is tested again before it shows anything.

### Fallbacks

The cursor is composed into the frame, and the plane shows nothing, in the same commit:

| Reason (`state`, `cursor_plane.fallbacks`) | When |
|---|---|
| `off` | `LIMEN_CURSOR_PLANE=off` |
| `no cursor plane` | no free cursor plane on the CRTC that takes `ARGB8888` linear; neither a dumb nor a GBM buffer could be made (logged once per CRTC by the backend); headless and nested |
| `larger than the plane` | the picture is wider or taller than the plane's buffer (a large client cursor, a large theme size at a high scale) |
| `client cursor not in shm` | a client cursor surface in a dmabuf (the CPU cannot read it) or in another shm format |
| `client cursor transformed` | a client cursor surface with a buffer transform or a viewport |
| `refused by the driver` | the `TEST_ONLY` commit made before the plane first shows anything (and after every resume) failed; the plane takes nothing until the next resume |
| `commit failed` | a cursor-only commit, or a frame carrying a change of the plane, failed with `EINVAL`, `ERANGE` or `ENOSPC`; the plane takes nothing until the next resume, and a frame composes the cursor at once |
| `transfer function` | the output's transfer function is not sRGB (none yet) |

Each reason is logged once (`auto`) or at every change of an output's reason (`on`). Captures and screenshots: screen captures paint the cursor themselves from their frame, as before (`crate::capture`; unchanged), so a capture with the cursor has it and one without has not; the debug socket's `screenshot` lays the plane's picture over the frame as the display engine does (premultiplied over, encoded values), so it shows what the screen shows.

### Proven without a display

| Claim | Test |
|---|---|
| show, move, hide: a request with the cursor plane's 10 (2 to hide) properties only, nothing of the primary plane or CRTC; the picture written once into the buffer not on screen; a picture already held shown unwritten | `cursor::tests::show_move_and_hide_touch_the_cursor_plane_only` |
| a frame carries the plane with the primary plane; that is no cursor-only commit | `cursor::tests::a_frame_carries_the_cursor_with_the_primary_plane` |
| too large, refused, refused until a resume | `cursor::tests::pictures_the_plane_cannot_take_are_refused` |
| a pending flip holds the cursor back (`EBUSY` avoided); at the flip one commit with the latest of 19 positions; nothing while a modeset is due | `cursor::tests::a_pending_flip_holds_the_cursor_back_and_the_latest_position_goes` |
| VRR: with frames coming the cursor waits for them up to 33 ms; on an idle desktop at once | `cursor::tests::with_vrr_frames_carry_the_cursor_while_they_come` |
| after a pause the plane is set again; turned off with its CRTC | `cursor::tests::after_a_pause_the_plane_is_set_again` |
| a modeset spares the other output's cursor plane, not one stale on its own CRTC | `cursor::tests::a_modeset_spares_the_other_outputs_cursor_plane` |
| plane choice (fewest CRTCs, not taken, LINEAR or implicit only), `SIZE_HINTS` parse and size, buffer filling, which errors refuse the plane | `planes::tests::cursor_planes_and_sizes`, `cursor::tests::size_hints_and_the_cap`, `pictures_fill_the_top_left_corner`, `which_errors_mean_the_driver_refuses` |
| turning, position math (every transform, half off the output, scale 1.25 on a second output), transfer encoding, blending | `cursor_plane::tests` |
| the arrow on the plane, out of the frame, at the composed cursor's place; the screen (frame + plane) equals the composed frame where the cursor is opaque or clear (within 1), its antialiased edge within 48 levels (the plane blends encoded values) | `clients` `cursor_plane::the_cursor_is_on_the_plane_and_looks_as_composed` (lavapipe) |
| 50 pointer steps over a still window: no frame due (none rendered, no frame callback), the plane at the new place | `clients` `cursor_plane::motion_moves_the_plane_without_frames` |
| refused by the driver, too large: composed in the same frame the plane goes off; back on the plane when it takes it again | `clients` `cursor_plane::what_the_plane_cannot_show_is_composed` |
| a client's shm cursor (translucent too) as it is, hotspot at the pointer rounded down; a new buffer a new picture; a buffer transform composed; hidden draws nothing and moves without frames | `clients` `cursor_plane::client_cursor_surfaces_on_the_plane` |
| two outputs, the second at 1.25 and turned 90: the picture scaled and turned, crossing makes a frame, then plane-only motion; the screen equals the composed one but for the edge | `clients` `cursor_plane::planes_follow_the_pointer_across_outputs_at_their_scales` |
| the lock: the arrow on the plane, not the session client's cursor | `clients` `cursor_plane::the_lock_shows_the_arrow_on_the_plane` |
| captures paint the cursor as before (equal to the composed screen), unpainted ones are the frame; a painted cursor moving makes frames | `capture` `cursor_on_a_plane_is_still_painted_into_captures` |
| 200 pointer steps over a still 1280x720 desktop: 0 frames due, 0 rendered, 0 pixels, 0 frame callbacks, 200 plane commits (composed: 200 frames) | `perf` `cursor_plane::pointer_motion_over_a_still_desktop_draws_nothing_on_a_cursor_plane` |
| RTX 4060 as an account with the render node only: `DRM_CAP_CURSOR_WIDTH/HEIGHT` 256x256; NVIDIA's GBM makes `CURSOR \| WRITE` `ARGB8888` buffers of 64x64 and 256x256 (LINEAR, stride width × 4), `gbm_bo_write` fills them and a map reads the same back | `scenarios` `scanout::a_gbm_cursor_buffer_holds_what_the_cpu_wrote` (hardware) |

Not proven, and why: everything that needs the card node or master. Dumb buffers (`CREATE_DUMB` is not allowed on a render node), `ADDFB2` of either buffer, the cursor plane's `IN_FORMATS` and `SIZE_HINTS` on nvidia-drm 620, every `TEST_ONLY` and real commit with the plane, the picture on the screen, flip events of cursor-only commits, whether nvidia-drm refuses a nonblocking cursor-only commit with a flip pending (`EBUSY`, avoided anyway) and how VRR on the G40B reacts. The installed driver's README (`/usr/share/doc/nvidia/README`, chapter 35) says nvidia-drm offers primary and cursor planes only, that applications can present through dumb buffers, and (an old line) that "buffer allocation and submission to DRM KMS using gbm is not currently supported" — which the GBM scan-out path proved wrong for the primary plane in the first runs; `nvidia_drm` runs with `modeset=Y fbdev=Y`. `--drm-probe` (as the desktop user, inside niri) now reports the cursor plane each output would use, its formats, `SIZE_HINTS`, buffer size and whether a dumb or GBM buffer with a framebuffer can be made.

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

Still unproven on hardware: VT switching with the new input and session code (and several switches in a row, a switch during a pending flip, a monitor changed while away), a start on an inactive VT with the new code, the `NO INPUT DEVICE` report, several monitors, direct scan-out (behind a flag; see the first-run check below), the cursor plane (CPU-filled buffers, on by default since branch of work; see [its checklist](#checklist-for-the-supervised-run-the-cursor-plane-2026-11-30)), drawing frames late, VRR.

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
2. **Cursor plane.** Superseded by [The cursor plane: checklist for the supervised run](#checklist-for-the-supervised-run-the-cursor-plane-2026-11-30) (CPU-filled buffers, on by default).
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
6. **Cursor plane.** Superseded: the cursor plane's buffers are no longer Vulkan images ([The cursor plane](#the-cursor-plane)). Turning an output off (`wlr-randr --off`) with the cursor on the plane must not fail with EINVAL (the plane is detached): in the new checklist.
7. **Screenshot.** `limen debug NAME screenshot` during an animation: right picture, and the next frames right.
8. **Direct scan-out.** With a full-screen client scanned out, turn the output off and on, and unplug it: the client gets its buffers back, nothing is logged about framebuffers.
9. **A lost device.** Not to be provoked on a machine in use. If a GPU reset happens (an Xid in `dmesg`): `the GPU device is lost; making a new one` then `the GPU device was replaced`, every output with a modeset, clients carry on.

## Checklist for the next supervised run (2026-11-29)

Changes of the fixes work on the DRM side, proven only by unit tests (`atomic::tests::modesets_do_not_block_the_loop`; the cursor image test of then is gone with the GPU-drawn cursor images) and by reading. From a text console as before, `RUST_LOG=limen::backend::drm=debug,limen=info`:

1. **Modesets that do not block.** The first modeset at start, a `--drm-mode` change through `wlr-randr`, and the resume modeset after a VT switch: each must still show the frame (no `commit failed`, in particular no `EBUSY`), and the `modeset` line must be followed by a page flip (`flips` in `state` growing). With two monitors: changing the mode of one must not make the other stutter (its `missed_vblanks` stays).
2. **Rescans without a forced probe.** Five VT switches away and back: the time from `session active` to the first `TEST_ONLY modeset accepted` (275 ms in the first session run) should drop to a few milliseconds. Unplug the monitor's cable while switched away and plug it back (or plug a second one in): limen must still see it after the switch back (`monitor connected`/`output added`), as before. A monitor plugged in while limen runs: `monitor connected` within a second.
3. **The cursor plane's images.** Superseded: the pictures are written by the CPU into the buffer the plane does not show, before the commit; no GPU work, nothing to wait for. The animated cursor is in the new checklist.
4. **Lock and state file.** `limen --features` lists `launcher-fd`; under the session launcher, lock the session and `cat "$XDG_RUNTIME_DIR"/wayland-*.state` (or the `LIMEN_STATE_FILE=` path from limen's output): `locked`; after the unlock `unlocked`.

## Checklist for the next supervised run (nestfix, 2026-11-30)

Frames that show no change are paced now (`Backend::frame_unchanged`, `pump::unchanged_wait`): the next frame of an output waits for the vblank the unchanged one was drawn for. Before, the DRM backend drew unchanged frame after unchanged frame until that vblank (all sampled at the same predicted time, so all unchanged; an output that never flips has no render budget, and it did that all the time), and since motion that shows nothing for 30 frames ends (`motion::unseen`), a motion could end after its first frame: a timed motion whose start moves less than a pixel a frame (ease-in), or, with two monitors, any motion on one while the other showed nothing of it. The count is also per output now, and an output that does not present (powered off, unplugged, the session switched away) has no say. Proven on the headless backend (`tests/scenarios/outputs.rs`: `another_outputs_frames_do_not_end_a_motion_shown_here`, `a_motion_goes_on_when_another_output_stops_presenting`) and in the nested backend (`frames_follow_each_host_window`), not on a display. From a text console, `RUST_LOG=limen::backend::drm=debug,limen=info`, the debug socket's `state` at hand (`motion`: `ended_unseen`, `unchanged_frames`):

1. **One monitor, a slow start.** A window moved by the window manager under a long timed motion with an ease-in curve (metator's motion settings, or the test window manager of `tests/support`): it must move all the way, visibly (`ended_unseen` stays put), and limen's CPU use while it moves must stay at about a frame's work per refresh (`top`: not a whole core).
2. **Two monitors, motion on one.** A window moving on the first monitor while the second shows nothing that changes: the motion runs to its end on the first (`ended_unseen` stays put), and `unchanged_frames` grows by at most the second monitor's refresh rate per second.
3. **A monitor unplugged mid-animation.** Unplug the second monitor's cable while a window moves on the first: the motion goes on to its end there.
4. **A monitor going to sleep mid-animation.** limen does not power monitors off itself yet (`DrmBackend::set_power` is not called by anything); a monitor's own power saving keeps the CRTC driven, so its output still presents. When a DPMS setting comes, check that a powered-off monitor makes no frames and that a motion on the other one goes on.

## Checklist for the supervised run: the cursor plane (2026-11-30)

From a text console, as in the first run, binaries of a work branch (`cargo build --release`), `RUST_LOG=limen::backend::drm=debug,limen::cursor_plane=debug,limen=info`, `--debug-socket` on, the debug socket's `state` at hand (`limen debug NAME state`: `frames`, `unchanged_frames`, `cursor_plane` {`moves`, `motion_frames`, `fallbacks`, `outputs`}, `backend.outputs[].cursor_plane` {`plane`, `size`, `buffers`, `shown`, `cursor_commits`, `deferred`, `tested`, `refused`}). The cursor plane is on by default; `LIMEN_CURSOR_PLANE=off` gives the old composed cursor for comparison.

0. **Probe** (inside niri, as the desktop user): `limen --drm-probe`, section "Cursor plane". Answer: the cursor plane's id for HDMI-A-1's CRTC; its `ARGB8888` modifiers (LINEAR listed?); `SIZE_HINTS` present or not; `DRM_CAP_CURSOR_WIDTH/HEIGHT` (expected 256x256); "a Dumb cursor buffer with a framebuffer: ok" (or Gbm, or the error: errno of `CREATE_DUMB`, of `ADDFB2`).
1. **Start.** `cursor plane` logged with plane, size and `buffers=Dumb` (or `Gbm`); no `the driver refuses the cursor plane`, no `cursor plane commit refused`. `state`: `cursor_plane.outputs.HDMI-A-1.composed` false, `backend...cursor_plane.tested` true, `refused` null. The arrow looks as before.
2. **No frames for motion.** Idle desktop, move the mouse for 10 s in circles. `frames` and `unchanged_frames` must not grow (a few at most, when the pointer crosses onto another surface and the client sets another shape); `cursor_plane.moves` and `cursor_commits` grow; `render_budget_us` unaffected. `nvidia-smi` GPU use near zero while moving. With `LIMEN_CURSOR_PLANE=off`: `frames` grows at the refresh rate while moving.
3. **Never doubled, never lagging, never torn.** Move fast across windows and text fields (the shape changes: I-beam, hand, resize arrows at window edges): one cursor at all times, its hotspot where clicks land (click a 1-pixel target, e.g. a window's close button edge). Compare lag with `LIMEN_CURSOR_PLANE=off` at 240 Hz (it should feel no worse; a cursor-only commit waits at most one refresh). A screenshot through the debug socket (`limen debug NAME screenshot /tmp/s.png`) shows the cursor where it is on screen.
4. **Hidden, typing.** A client that hides the cursor (a video player in full screen after its timeout, or `set_cursor(NULL)`): no cursor, motion still draws no frames.
5. **A client cursor.** A GTK program (its own `wl_shm` cursor surface, e.g. a busy spinner while it loads; or Firefox): it shows and animates, no stale or half-drawn image, no flicker between the plane and a composed cursor. A program with a dmabuf cursor (none common) is composed: `client cursor not in shm` in `fallbacks`.
6. **Scale 1.25.** `[[output]] scale = 1.25` (or `wlr-randr --scale 1.25`): the cursor as large as composed (compare with `LIMEN_CURSOR_PLANE=off`), crisp, hotspot right.
7. **Rotated output.** `wlr-randr --transform 90`: the arrow turned with the screen (pointing to the top-left of the turned picture), moving the right way, hotspot right at all four edges.
8. **The lock.** `victi-lock` (or the session's lock): the arrow over the lock, never a session client's cursor; moving it draws no frames; unlock: the client's cursor back.
9. **Screenshots and casts.** A screenshot with the cursor (`grim -c` or the portal with the cursor) has it, one without has not; a screen cast with the cursor embedded follows the pointer smoothly (frames are made for it while it records); stop the cast: motion draws no frames again.
10. **Two monitors** (if a second is at hand): the cursor crosses the seam without a jump or a doubled cursor (on the seam it is on both planes); a modeset of one (`wlr-randr --mode` on the other) does not make the cursor vanish on the first (`spare_cursor_planes`); unplug/replug the second: no `EINVAL` (its plane is detached with its pipe).
11. **Output off and on.** `wlr-randr --off` then `--on` for an output with the cursor on it: no `EINVAL` (the plane is detached with the CRTC), the cursor back afterwards.
12. **VT switch and back** (5 times, once while moving the mouse): the cursor back at its place after each return, `tested` true again (a new `TEST_ONLY`), no `EBUSY` warnings.
13. **Suspend and resume** (`systemctl suspend`, if that is acceptable): the cursor back after the resume, no `commit refused`.
14. **VRR** (if the G40B is VRR-capable over HDMI and `--drm-vrr` is used): on the idle desktop the cursor moves at full rate; with a game or `vkcube` running, moving the mouse does not raise the refresh rate shown by the monitor's OSD beyond the game's frame rate, and the cursor follows at the game's frame rate (at least 30 Hz).
15. **Failure modes.** `no cursor plane: ...` with an errno (no buffers: the composed cursor stays; report the errno and `buffers`), `the driver refuses the cursor plane (EINVAL)` (the warning carries the request: report it; the cursor is composed until the next VT switch), a cursor shown at the wrong place by a fixed offset (report the position from `state` and where it is on screen), garbage or a striped cursor (the buffer's layout: try the other kind of buffer, `LIMEN_CURSOR_BUFFER=gbm` or `=dumb`, and report which shows it right; `LIMEN_CURSOR_PLANE=off` meanwhile), a cursor that stays behind after a VT switch (the plane not set again: report the log).

## Running it later

```
limen --backend drm [--drm-connector HDMI-A-1] [--drm-mode 1920x1080@60] [--drm-format auto|8bit|...] \
      [--drm-allocator vulkan|gbm] [--drm-no-fence] [--drm-vrr] [--drm-draw-at-once] \
      [--drm-direct-scanout] [--drm-cursor-plane] [--drm-keep-frame-on-exit | --drm-blank-on-exit] \
      [--no-tap] [--natural-scroll] [--kiosk -- COMMAND...]
```

from a console login, with the usual `--socket`, `--wm-socket` and `--fallback-placement`. `LIMEN_CURSOR_PLANE=off|on|auto` (default `auto`) switches the cursor plane; `--drm-cursor-plane` is `on` where the variable is not set. `victi-session`'s launcher passes `--backend drm`. Without `--drm-connector` every connected monitor is driven; per-monitor settings go in `limen.toml` `[[output]]` entries (matched by connector name or EDID identity) or come from `wlr-output-management` tools.
