# limen as a window: the nested backend

`limen --backend nested` runs limen as a window inside another Wayland compositor (niri, KWin, another limen, ...): for development, and for showing the desktop without taking over the machine. Inside the window everything is the real compositor: the window manager protocol, motion, glass, dmabuf clients, the debug socket. With `--nested-outputs N` it opens N windows, each one output of limen's layout.

Code: `src/backend/nested/`. Tests: `tests/nested/`.

## Try it on your desktop

Inside any Wayland session (`WAYLAND_DISPLAY` is set), with a built tree (`cargo build --release`; the binaries are `target/release/limen` and `target/release/stub-client`):

```
tools/try-nested.sh
```

or by hand:

```
limen --backend nested --socket limen-nested --fallback-placement &
WAYLAND_DISPLAY=limen-nested stub-client --window wallpaper=000000 --pattern showcase \
    --window stripes=000000 --pattern stripes &
WAYLAND_DISPLAY=limen-nested stub-client --layer panel=00000000 --layer-anchor bottom,left,right \
    --layer-size 0x120 --layer-exclusive 0 \
    --material 'inset=16;radius=28;blur=18;refraction=10,22;tint=ffffff,0.12;rim=0.6,1.5'
```

What to expect:

- A window titled `limen` (app id `limen`) with limen's dark blue-grey background, two windows side by side in columns (a colourful test picture and black-and-white stripes over red, green, blue and yellow blocks), and a glass panel along the bottom over both: blurred, refracting at its rounded edge, with a light rim. Under niri the window is tiled like any other; under a floating compositor it opens at 1280x720 (`--size`), or smaller if the screen is.
- Resizing the window is a new mode of limen's output: the two windows are laid out again, the panel follows the width. A fractional scale of the host (niri's `scale 1.5`) is limen's output scale; the frames are drawn at the window's size in screen pixels, so text and edges stay sharp.
- The mouse and keyboard work inside it as on any window. Over the window the host shows its own default cursor (or limen's arrow where the host lacks `wp_cursor_shape_v1`).
- **Ctrl+Alt+G** grabs the host's input: the host is asked to stop its own keyboard shortcuts while the window has focus (`keyboard-shortcuts-inhibit`) and to keep the pointer inside the window (pointer confinement), so that Super (or under nested niri, Alt) bindings reach limen and its window manager. The title then reads `limen [input grabbed: Ctrl+Alt+G releases]`. Ctrl+Alt+G again releases. niri shows nothing else; it may ask nothing either (it grants inhibitors without a prompt).
- Closing the window stops limen (exit status 0) and its clients with it. If the host compositor dies, limen stops with an error.
- With nothing changing inside, limen draws nothing; when the window is hidden (another workspace), it does not draw either.

Several outputs:

```
limen --backend nested --socket limen-nested --fallback-placement --nested-outputs 2 &
```

- Two windows, titled `limen NESTED-1` and `limen NESTED-2` (app id `limen` for both), each one output of limen: `NESTED-1` and `NESTED-2`, side by side in limen's layout, left to right in window order unless `limen.toml` places them (`[[output]] name = "NESTED-2"`, `position`). A window moved into the second window's output shows there; the pointer crosses from one window to the other as from one monitor to the next, as far as the host lets it.
- Each window has its own size and scale: resizing one changes only its output (the outputs to its right move along), and one on a monitor with another scale takes that scale.
- Up to 8 (`--nested-outputs 1` to `8`; 1 is the default and gives the single window above, titled `limen`).

`limen` without `--backend` inside a Wayland session also starts nested (see [Which backend](#which-backend)).

## Design

### The host connection

limen is a plain Wayland client of the host (`host.rs`, wayland-client through libwayland, so that Vulkan's WSI can be handed the `wl_display`): `wl_compositor`, `xdg_wm_base` (both required), and, when there, `wl_shm`, `wl_seat`, `wp_presentation`, `wp_viewporter`, `wp_fractional_scale_v1`, `xdg-decoration` (server-side asked for), `pointer-constraints`, `keyboard-shortcuts-inhibit`, `wp_cursor_shape_v1`, `linux-dmabuf` (its default feedback's main device picks the GPU). One `xdg_toplevel` per output, all on the one connection: app id `limen`, title `limen` for a single window, `limen NESTED-k` for window k of several, minimum size 160x120.

The connection's fd is a calloop source. Events are collected while the queue is dispatched and then handled with the whole compositor at hand (`HostEvent`, `mod.rs`). Every host object that belongs to one window carries the window's index as its user data (the surface, xdg_surface, toplevel and fractional scale object, frame callbacks, presentation feedback, the shm buffers, the shortcuts inhibitor), and the events it brings say which window they are about; `wl_keyboard.enter` and `wl_pointer.enter` name the window by its surface. Start-up waits up to 10 s for the first configure of every window, so each output starts at the size the host chose.

### One window, one output

Window k (from 1) is output `NESTED-k` (make `VictiDE`, model `limen nested`), and everything of the output is the window's own (`NestedOutput` in `mod.rs`; its host objects are `HostWindow` in `host.rs`): its `wl_output` global, its size and scale (from that window's configure and preferred scale), its presenter (a Vulkan surface and swapchain, or shm buffers), its frame texture and renderer state (`OutputRenderState`), its frame scheduling on that window's frame callbacks, its presentation feedback, frame counters, the session lock's `frame_shown`, its suspended state, and its retry and wait-for-buffer state. All windows render on the one GPU device; the adapter is chosen so that it can present to every window. A frame of an output renders that output only (`Limen::output_due`). limen lays the outputs out like any others (`Limen::outputs_changed`): left to right in window order, unless `limen.toml` or `wlr-output-management` says otherwise. The host's scale for a window wins over `limen.toml`'s scale for its output (`Backend::output_pins`). A nested output cannot be disabled; its window can be closed.

### Frames

Every frame is rendered by the normal pipeline (compose and glass in linear light into `Rgba16Float`, then the present pass) into the backend's frame texture, 8-bit and not `*Srgb`: the present pass encodes linear light to sRGB in the shader, exactly as on DRM. The frame is then handed to the host one of two ways (`present.rs`, `--nested-present auto|wsi|shm`):

| Path | How | When |
|---|---|---|
| `wsi` | `wgpu::Surface` from the raw `wl_display` and the window's `wl_surface` (Vulkan `VK_KHR_wayland_surface`); the frame is copied into the acquired swapchain image (`Bgra8Unorm`, colour space sRGB, alpha opaque) and presented; the Vulkan driver attaches and commits (dmabufs on NVIDIA, `wl_shm` on lavapipe) | `auto`, when the adapter can present to the window with a non-`*Srgb` 8-bit format and copies into it (chosen per window) |
| `shm` | the frame is copied into memory and written into a `wl_shm` `XRGB8888` buffer (up to three, reused after `wl_buffer.release`); limen attaches and commits | `auto` when WSI is unusable (no surface support, no usable format, driver error); always with `--nested-present shm` |

No `*Srgb` swapchain format is used while a plain one exists, so the hardware never encodes on top of the shader; if a driver offered only `*Srgb` formats, the present pass would leave the encoding to the hardware instead (it does that for every `*Srgb` target), never both.

Present mode: Mailbox, else Immediate, else FIFO. limen paces itself on the host's frame callbacks, so presenting never needs to wait for the host and the event loop never blocks in the driver.

Waits for the GPU are bounded (`GPU_WAIT`, 10 s): the shm path's copy and its map callback; acquiring a swapchain image (wgpu's one-second timeout, then a retry). Making the swapchain again (a new size, an outdated or lost swapchain) and dropping it make wgpu-hal call `vkDeviceWaitIdle`, which has no bound, so limen waits for the GPU itself first: on a timeout it keeps the old swapchain and tries again with the next frame, and at exit it leaks the swapchain. Device creation gives up after 60 s. Submissions and the present hold the device's submission lock (`GpuDevice::submission_lock`).

A third path, dmabufs from exported Vulkan images as the DRM backend allocates them (`drm/alloc.rs`) attached through the host's `zwp_linux_dmabuf_v1`, would avoid the copy of the shm path on a GPU whose WSI is unusable; it was not needed on any driver tried and is not written.

### Frame clock

- Each output runs its own clock on its window's frame callbacks. A change asks every output for a frame (`schedule_frame`). An output with no frame with the host draws at once (on the next turn of the event loop, woken by a calloop ping: an idle callback asked for outside an event source's callback, as the window manager's update does, would wait for the next event, and the loop could sleep with a frame due); otherwise when the host's frame callback for its last frame comes. An output whose damage finds nothing changed on it draws nothing, and since nothing was committed, no callback paces its next frame: that waits one refresh of the host (`NestedBackend::frame_unchanged`). Before, while anything moved, such frames followed each other as fast as they could be made: a busy loop, which in a release build also made thirty "unseen" frames within a millisecond and ended every motion after its first frame (`frames_follow_each_host_window` failed in the package build, which tests with `--release`; a debug build is slow enough that every frame moved a pixel).
- Before each present limen asks for `wl_surface.frame` and `wp_presentation.feedback`; both are double-buffered, so they ride on the commit that shows the frame, whether limen or the driver makes it.
- Unchanged frames (damage finds nothing) are neither drawn nor presented, and ask for no callback: with nothing changing nothing happens at all.
- A hidden window gets no frame callbacks (or one a second, depending on the host), so limen draws nothing more than that for its output; the other windows' outputs go on; animations inside resume when the window is shown.
- Presentation feedback to limen's clients is answered from the host's `wp_presentation_feedback` (its time, refresh, sequence and flags; the host's clock must be `CLOCK_MONOTONIC`, else the time it was learnt is used), or at the frame callback where the host has no `wp_presentation`. The host's refresh becomes the output mode's refresh.
- A present that finds no free swapchain image or shm buffer is retried (16 ms timer, or when the host releases a buffer); the frame is drawn again then.

### Size and scale

`geometry.rs`, per window. The size of a window's `xdg_toplevel.configure` is its output's logical size. A dimension the host leaves to limen (0) is the current one, else `--size` (1280x720), no larger than `configure_bounds`. The host's preferred scale is the output's scale: `wp_fractional_scale_v1.preferred_scale` (with a `wp_viewport` whose destination is the logical size, buffer scale 1), else `wl_surface.preferred_buffer_scale` (integer, `set_buffer_scale`), else 1. Buffers are `round(logical × scale)` pixels.

A new size or scale is a new mode of that window's output (physical size, the scale; `Scale::Fractional` for a fractional one, whose integer advertised to `wl_output` clients is rounded up): its swapchain is reconfigured, the layout is made again (outputs to its right move along), the scene's output areas and the layer map follow, fallback placement lays windows out again, and the window manager hears of it in its next update like of any output change. The configure is acknowledged with the first frame at the new size; a configure that changes nothing is acknowledged at once.

For a fractional scale the renderer takes a scale as `f64` (`render_frame`), and the output's logical area is its mode divided by the fractional scale.

### Input

The host seat's events go into limen's input path (`Limen::inject`), as libinput's do on DRM:

- keyboard: the host's keymap (`wl_keyboard.keymap`) replaces limen's (`set_keymap_from_string`, so limen's clients get it too); keys by evdev code; the host's locked modifiers (Caps Lock, Num Lock) and layout group are taken over when they differ (the bits mean the same, since the keymap is the host's); the repeat rate and delay become those limen sends its clients. Keys still held when the window loses the keyboard are released.
- pointer: motion (in logical coordinates local to the window the pointer entered; limen adds that window's output's position in its layout to make them global, so the pointer goes from one window to the next as from one monitor to the next), buttons, scrolling with its source, continuous values, wheel steps (`axis_value120`, or `axis_discrete` × 120 before wl_pointer 8) and stops, gathered per `wl_pointer.frame`.
- touch: not forwarded (limen's input path has no touch yet).
- Ctrl+Alt+G (`input.rs`, matched on evdev codes, its G press and release never reach clients) toggles the grab: a `zwp_keyboard_shortcuts_inhibitor_v1` on every window (the host applies the one of the window with its keyboard focus, so Super bindings reach limen whichever window has it) and a persistent `zwp_confined_pointer_v1` on the window that had the keyboard focus when Ctrl+Alt+G was pressed. Only one window confines the pointer: confined in every window, the pointer would be trapped in the first one it enters and the other outputs cut off. Every title says whether the grab is on, and when the host refuses or lacks the protocols; the debug socket's `state` shows what the host says is in effect (`backend.grab`, with `confined_to`).
- cursor: on `wl_pointer.enter` limen sets the host's default shape through `wp_cursor_shape_v1`, else its own arrow (the DRM backend's, drawn on the CPU into a `wl_shm` cursor surface at the integer scale). Client cursors inside limen are not shown yet (limen does not draw them on any backend).

### Stopping

`xdg_toplevel.close` of any window stops the event loop: limen exits with status 0, its sockets removed. (Closing one of several windows could instead remove its output and stop with the last; it stops, as one window does, which is simpler and what a person closing a limen window expects.) An error on the host connection (the host died or dropped limen) stops it with `limen: lost the connection to the host compositor (...)` and status 1. On the way out every Vulkan surface is destroyed before the `wl_surface` it was made on.

### Which backend

- `--backend headless|drm|nested` names one.
- Without `--backend`: `nested` when `WAYLAND_DISPLAY` is set and not empty (inside a Wayland session), else `drm` (a console). `BackendKind::automatic`.
- The library default (`Options::default()`, used by the in-process tests) stays `headless`; the scenario tests that start the binary pass `--backend headless`; `victi-session`'s launcher always passes `--backend` (default `drm`, `--backend nested` for a session in a window).

### The session lock

The lock's questions to the backend (`Backend::frame_shown`, `docs/architecture.md`, The session lock): a committed frame counts as shown when the host's presentation feedback says so (feedback comes in commit order, so older frames are done too), or at its frame callback on a host without `wp_presentation`. While the host says the window is `suspended` (the `xdg_toplevel` state of xdg-shell 6, read from each configure; `output_visible` is false then), a committed frame is enough: the host shows the last committed buffer when it shows the window again. A window hidden without that state waits for a real presentation. When a lock starts and ends, the renderer's kept images are dropped, and the next frame is committed without waiting for the host's frame callback where presenting never waits in the driver (shm, WSI Mailbox or Immediate), so the host holds a lock frame even for a window it gives no callbacks.

### A lost GPU device

As on the other backends (`docs/gpu-errors.md`): frames go on without drawing, and a new device takes over. Each window's swapchain is dropped and made again on a new Vulkan surface (the old swapchain goes on a thread, waited for at most `GPU_WAIT`); a window on the shm path keeps its buffers and gets a new staging buffer; every output draws and presents its next frame in full. The debug socket's `state` has `gpu` (`device`, `lost`, `recoveries`, `attempts`, `given_up`); with `LIMEN_TEST_HOOKS=1`, `test-lose-gpu now|submit` loses the device for tests.

### The debug socket

`state` has a `backend` object; for nested: the adapter, the presentation path (`present.path` `wsi` or `shm`, format, present mode), logical and buffer size, scale and frames presented of the first window (as with one window), `windows` with the same for every window (its output, title, frames shown, suspended), the windows with the pointer and the keyboard focus, the grab, and the host's optional protocols. `outputs` lists `NESTED-1` ... with their areas in the layout and per-output frame counts; `screenshot PATH NESTED-2` writes one output's last frame.

## What was verified

Machine: an RTX 4060 (NVIDIA 620.73.04), Mesa 26.3.1 (lavapipe), niri 26.04, KWin 6.8.3. "lavapipe" means both host and nested limen on lavapipe (software Vulkan); "NVIDIA" both on the GPU.

| Host | lavapipe | NVIDIA |
|---|---|---|
| limen headless (in-process, `tests/nested`) | WSI (Mailbox; Mesa's software WSI attaches `wl_shm`) and shm: all scenario tests pass | WSI (Mailbox; NVIDIA's WSI attaches dmabufs, host limen imports them with explicit sync) and shm: all scenario tests pass |
| KWin 6.8.3, `--virtual`, private D-Bus | WSI; integer and fractional (1.5 via `kscreen-doctor`) scale, `configure_bounds`, server-side title bar; picture checked by screenshot (`spectacle`) | WSI; picture checked by screenshot |
| niri 26.04 (run in a window of a headless limen) | WSI; fractional scale 1.5 from the first configure; pointer through both; the grab: niri inhibits its shortcuts and confines the pointer, a niri binding reaches limen while grabbed and niri again after release (`grab_under_niri`) | the same (niri rendering with NVIDIA's GLES) |

The scenario tests (`tests/nested`):

- `nested_frame_reaches_the_host` / `..._through_shm`: glass over a test picture inside; the host's frame where it draws the window equals the nested limen's own frame within 1 per channel, on both paths;
- `host_resize_is_a_new_output_mode`: the host's window manager resizes the window; the nested output, its usable area, the buffer size and the layout of its windows follow, and the host shows the new frame, pixel for pixel;
- `host_input_reaches_a_nested_client`: a key, motion (with surface coordinates), a button and a wheel step injected into the host reach a client inside; Ctrl+Alt+G toggles the grab and shows in the title, and its G never reaches the client;
- `nested_limen_stops_when_the_window_is_closed` (status 0, sockets removed, clients gone) and `..._when_the_host_dies` (host SIGKILLed: status 1, the message, socket removed);
- `frames_follow_the_host`: no frame drawn, presented or composed by the host while nothing changes; a 1.5 s animation is drawn at the host's pace (about 90 frames at the host's 60 Hz, never faster); with the window hidden by the host's window manager, 2 frames in 2 s while a motion runs inside (until the frame ping, this part passed only because the nested limen's event loop slept through the motion);
- `session_lock_inside_a_nested_limen`: an in-test lock client locks the nested limen; `locked` comes after the host drew a locked frame, no host frame shows a session pixel from then until the unlock, nor any nested frame made while locked; the host shows the lock surface, then the session again;
- `nested_lock_waits_for_the_host_to_show_it`: the host's window manager hides the window, the lock starts: no `locked` while hidden; shown again, `locked` comes and the first host frame with the window shows the lock;
- `two_nested_outputs_are_two_host_windows` / `..._through_shm` (`--nested-outputs 2`): the host has two windows of app id `limen` titled `limen NESTED-1` and `limen NESTED-2`; the nested `state` lists the outputs `NESTED-1` at (0, 0, 640x480) and `NESTED-2` at (640, 0, 600x400), make `VictiDE`, model `limen nested`; the nested window manager sees two outputs with distinct `wl_output` globals; each host window equals its own output's frame within 1 per channel; a blue client placed at nested x 690 shows in the second window (at 50, 60 in it) and not at all in the first, a red one on `NESTED-1` the other way round; on both paths (one swapchain or one set of shm buffers per window);
- `host_resize_of_one_window_changes_only_its_output`: the host shrinks the second window to 500x300: `NESTED-2` takes that mode and buffer size, `NESTED-1` keeps its mode; the host narrows the first window to 560: `NESTED-2` moves to x 560; each host window shows its new frame, pixel for pixel;
- `input_in_the_second_window_reaches_its_output`: a client on `NESTED-2` at nested (740, 50); host pointer motion 150, 80 into the second window enters it at (50, 30) (nested pointer at 790, 80), further motion and a button reach it, a key reaches it through the focused second window; the pointer moved into the first window is at the first output's coordinates; Ctrl+Alt+G shows in both titles and confines the pointer to the focused `NESTED-2`, and its G never reaches the client;
- `frames_follow_each_host_window`: idle, neither output commits a frame; a 1.5 s motion on each output is drawn on each at the host's pace (about 90 frames each on the GPU; on lavapipe 66 to 90 for the second); with the second window hidden by the host's window manager, a motion on each output draws about 90 frames on `NESTED-1` and 2 on `NESTED-2` in 2 s; shown again, `NESTED-2` draws and its motion ends;
- `closing_one_of_two_windows_stops_the_nested_limen`: the host closes the second window; the nested limen exits with status 0 and both windows go;
- `a_lost_device_is_replaced_in_a_nested_limen` / `..._through_shm`: the nested limen's device is lost (at a submission, or at once); a new one takes over, the window presents through the same path again, and the host shows the nested frame pixel for pixel;
- `grab_under_niri` (ignored by default; needs `niri`): `cargo test --test nested -- --ignored niri`.

Not verified:

- a real desktop: niri on NVIDIA driving a monitor (only niri nested in a headless limen, on the same GPU, was tried) and real input devices;
- hosts with integer `preferred_buffer_scale` only (KWin and niri send fractional scales);
- the shm fallback was forced, never needed: WSI worked on every driver and host tried;
- several outputs under niri or KWin (only under a headless limen host), and windows on monitors with different scales.

## Not done

- Touch, tablets, gestures from the host; client cursor surfaces (limen draws none on any backend yet).
- A dmabuf presentation path (see Frames).
- `wl_output` scale of hosts without `preferred_buffer_scale` and fractional scaling (old hosts): such a window stays at scale 1.
- Clipboard and drag and drop between the host and the nested session.
