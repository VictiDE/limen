# Screen capture

limen hands frames of an output or of one window to clients, through the standard protocols. PipeWire and D-Bus stay out of the compositor: screen sharing for applications goes through `victi-portal`, an `xdg-desktop-portal` backend that is an ordinary client of these protocols.

## Protocols

| Protocol | Version | What for |
|---|---|---|
| `ext-image-capture-source-v1` | 1 | sources: an output (`ext_output_image_capture_source_manager_v1`, from a `wl_output`) or a window (`ext_foreign_toplevel_image_capture_source_manager_v1`, from a toplevel handle) |
| `ext-foreign-toplevel-list-v1` | 1 | the list of windows (title, app id, identifier), for choosing one; a secret window's title is never told (empty) |
| `ext-image-copy-capture-v1` | 1 | sessions and frames into shm or dmabuf buffers, damage, presentation time, cursors painted in or as cursor sessions |
| `wlr-screencopy-unstable-v1` | 3 | the older protocol that many tools still speak (wf-recorder 0.6 speaks only it; grim before 1.5): output and region frames on the same core |

All of them are offered to every client that is not sandboxed. A client that connected through a `wp-security-context-v1` listener (Flatpak) does not see any of these globals (`protocol::security::is_restricted`, the filter of each global), so a sandboxed application shares the screen only through the portal. X11 programs are toplevels of `xwayland-satellite`, an ordinary client: their windows are in the toplevel list and are captured like any other window, and the satellite itself (not sandboxed) sees the globals.

The code is `src/capture/` (`mod.rs`: state, when frames are due, delivery, policy, counts; `source.rs`; `copy.rs`: ext-image-copy-capture; `screencopy.rs`; `gpu.rs`: targets, conversion, completion; `cursor.rs`) and `src/scene/capture.rs` (a window's surfaces drawn alone).

## What a capture shows

**An output** is the frame limen composed for it; every output of the layout is a source of its own (`ext_output_image_capture_source_manager_v1` from its `wl_output`, wlr-screencopy with that `wl_output`). The working image of that frame (linear light, `Rgba16Float`, composed upright with a margin towards neighbouring outputs, see the architecture's Outputs) is converted into the client's buffer by the present pass, the same pass and pipeline, with the same transform and the same cut-out, that make the output's own image. A capture of a headless output therefore equals its screenshot byte for byte (shm, and dmabuf through sRGB views; see below). The frame is in the output's buffer orientation (the mode's, turned by the output's transform as the scan-out is) and the frame's `transform` event says the output's transform. The buffer size is the output mode's size in pixels; a new mode sends new constraints. An output that leaves the layout (unplugged, disabled) stops its sessions (`stopped`, a waiting frame fails with `stopped`), its cursor sessions get `leave`, and its waiting wlr-screencopy frames fail.

**A window** is its surface, subsurfaces and popups drawn alone (`Scene::window_alone`):

- at the window geometry's origin, in a buffer of the window geometry's size times the window's scale (the highest scale of the outputs it is on, as the window is asked to draw; the primary output's for a window not shown); popups are cut at that edge; its frames are made with the frames of the output that shows most of it;
- without the window manager's placement (position, box fitting, scale, opacity, clip): the window as its client drew it;
- without decorations: those are the window manager's surfaces, not the application's;
- over the background colour, in a working image of the capture's own, with the normal passes, then converted by the present pass like an output.

Glass on a captured window: a material region shows what is behind its surface, and a window captured alone has nothing behind it but the empty desktop. So its glass blurs, refracts and tints the background colour, never another window or the wallpaper, and is otherwise drawn as on screen (rim light, frost, tint, rounded shape). Glass that is fully clear shows the background colour. The decision keeps captures honest (nothing of other windows leaks into a window share), deterministic, and opaque: every capture has alpha one, in `ARGB8888` too. `tests/capture` checks it: a glass window over a red window shows red on screen and none in its capture.

A window keeps its captures while hidden by the window manager (on another workspace, say), and gets frame callbacks every frame while it is captured, so it keeps drawing. A window that unmaps or closes stops its sessions (`stopped`, and a waiting frame fails with `stopped`) and is closed in the toplevel list.

## When a frame is due

A session's first frame comes at once (at the output's next frame). Every later one waits until the source changed:

- an output: the output rendered a new frame (its damage tracker found a change);
- a window: the window's own damage tracker, in its capture state, found a change in the window's surfaces (moving or covering the window changes nothing for it);
- with a painted cursor: also when the pointer moved.

A `capture` request asks the backend for a frame; the frame that serves it is the output's next one (`Limen::output_due` calls `capture::frame_rendered` right after `render_frame`, while the working image is current). So nothing is rendered for a capture that the output does not render anyway, except a captured window's own image.

Damage: a session's first frame carries the whole buffer; later ones what changed since the session's last frame (the output frames' damage from a history of the last 32 output frames, in the buffer's pixels; all of it when the history does not reach back that far or a frame failed), a window capture its own window's damage, and with a painted cursor where it was and is. `damage_buffer` from the client is accepted and checked; every capture still redraws the whole buffer, which covers it.

wlr-screencopy: `copy` takes the next output frame, `copy_with_damage` the next one that differs from what the same client last copied with it (the first one at once, as wlroots does), with the damage since that copy inside the frame's region.

Presentation time is when limen made the frame (`CLOCK_MONOTONIC`); on DRM the scan-out happens at the following vblank.

## Buffers

Every session advertises its constraints when it is made and again when they change (a window resized: `buffer_size`, formats, `done`; a frame whose buffer no longer fits fails with `buffer_constraints`):

- shm: `XRGB8888` and `ARGB8888` (the formats limen's `wl_shm` offers);
- dmabuf, where the GPU can draw into dmabufs (a device with a DRM render node; not lavapipe): `dmabuf_device` is the render node, and `dmabuf_format` lists, for `XRGB8888`, `ARGB8888`, `XBGR8888`, `ABGR8888`, `XBGR2101010`, `ABGR2101010`, `XRGB2101010` and `ARGB2101010`, every modifier the device can import a dmabuf with as a colour attachment (asked of Vulkan: `VkDrmFormatModifierPropertiesListEXT` with `COLOR_ATTACHMENT`, then `vkGetPhysicalDeviceImageFormatProperties2` for a dma-buf import with that usage). On the RTX 4060 (driver 620.73.04) every format gets the NVIDIA block-linear modifiers.

A cursor image session offers shm `ARGB8888` only. wlr-screencopy frames advertise `XRGB8888` shm and, for whole-output frames with dmabuf support, `XRGB8888` as a dmabuf (the client picks the modifier from `zwp_linux_dmabuf_v1`); region frames are shm only.

### dmabuf: drawn in place

The client's dmabuf is imported as a `VkImage` with `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT`, the client's modifier and plane layout, colour-attachment usage and its own dedicated memory (the dmabuf), wrapped for wgpu with `texture_from_raw` and `create_texture_from_hal` in the `COLOR_TARGET` state. The present pass draws straight into it: no copy at all. For 8-bit formats the image is created with `MUTABLE_FORMAT` and an `*_SRGB` view where the device allows that for the modifier (asked with a `VkImageFormatListCreateInfo`), so the hardware encodes sRGB exactly as it does for the headless output's `Rgba8UnormSrgb` image: on the RTX 4060 every 8-bit capture into a dmabuf equals the screenshot byte for byte. Where no sRGB view is allowed, and for 10-bit formats, the shader encodes. `XRGB2101010`/`ARGB2101010` are drawn as `A2B10G10R10` with red and blue swapped by the shader, as the DRM backend does for scan-out.

Ownership: before the pass the image is acquired from `VK_QUEUE_FAMILY_FOREIGN_EXT` (old layout `UNDEFINED`: every pixel is drawn), after it released back in `GENERAL`, in the same submission, like scan-out images. Imports are kept per buffer (PipeWire cycles through a few buffers) and forgotten when the client destroys the buffer.

### shm: one readback

The present pass draws into a staging texture in the buffer's byte order (`Bgra8UnormSrgb`), which is copied (cut to the region, for wlr region frames) into a mappable buffer, and from there into the client's memory when the mapping completes.

### Never blocking the loop

Every capture is its own submission. Its completion is noticed by polling the device without waiting (`PollType::Poll`), after every dispatch and from a 1 ms timer while anything is in flight: `on_submitted_work_done` for dmabufs, so `ready` is sent only once the GPU has written the buffer (no implicit fences needed, which NVIDIA does not attach), and the buffer mapping for shm. A capture the GPU has not finished within 2 s fails (`unknown`); the client may retry. A client that disconnects mid-capture leaves a job whose results are dropped.

## Cursors

The screen shows the client's cursor surface or a named shape from the xcursor theme (`src/cursor.rs`); the headless backend draws it only when asked. The cursor is not composed into the working image: the present pass lays it over the frame (sampled at each pixel's centre and blended in linear light, as one more composed quad would be). So an output's working image is its frame without the cursor, and captures take it either way, with the same picture as the screen (shape, hotspot, scale), whether the screen draws it or not:

- `paint_cursors` (ext) and `overlay_cursor` (wlr): the present pass that converts the frame into the client's buffer lays the screen's cursor over it, at the same place and in the same orientation as on the screen (an output capture of a headless output that draws the cursor equals its screenshot byte for byte, cursor included). For a window: where the pointer is over the window, through the window manager's placement, at the window's capture scale (the cursor itself is not scaled with the window). Without them, no cursor; until this branch the DRM backend's frames had the cursor in them, so captures there showed it whether asked or not.
- Cursor sessions: `enter`, `position` (the pointer, in the source's buffer pixels), `hotspot` (the picture's, sent again when a new shape moves it) when the picture meets the source, `position` when it moves, `leave` when it no longer meets it or the cursor is hidden. The image session's frames are the screen's picture as `ARGB8888` (premultiplied), made on the CPU: the theme's image, resampled where the source's scale asks for another size, or the client's cursor surface read from its `wl_shm` buffer at its logical size times the scale. A new picture (another shape, a new client buffer) makes the next frame due and, if its size differs, sends new constraints (the waiting frame fails with `buffer_constraints`). A client cursor surface in a dmabuf is handed out as the theme's default arrow; its subsurfaces are not drawn, on the screen either.

## Privacy and the session lock

`Limen::capture_policy()` is the one place that says what a capture may see:

- `Everything`: outputs and windows;
- `LockSurfacesOnly`, while the session is locked. No pixel of the session may leave limen:
  - output captures go on: they are the composed frames, which while locked hold only lock surfaces (the scene's rule);
  - a window's capture is black: it is drawn from no surfaces over black, and the painted cursor is left out; window cursor sessions get no positions;
  - when the lock starts, every capture already on the GPU is cancelled before anything more is handed out (`capture_poll` checks first): a shm result is never written into the client's buffer, and a dmabuf is overwritten with black by a pass queued after its copy; those frames fail (`unknown`) and the next frame of every session is due at once;
  - on lock and unlock every window capture drops its render state (working and glass images), and wlr `copy_with_damage` histories are cleared.

`capture_policy` returns `LockSurfacesOnly` from the moment a lock is asked for (`ext-session-lock-v1`, `scene.lock`) until a valid unlock, whatever a test forced (`Limen::force_capture_policy` applies only while unlocked). The lock's start and end also run `capture_poll` at once, so captures on the GPU are cancelled in the same dispatch that starts the lock.

**Secret windows are plates in captures** (`limen.toml` `[capture] hide_secret`, default `true`, live). A window the window manager marked secret (`limen_window_v1.set_secret`; metator marks the well-known password managers, `victi_config::SECRET_APPS`, even where the person's own `[[rules]]` replaced the default ones, and what its rules mark `secret`) or a window of `PROTECTED_APPS` (password, polkit and secret prompts) is drawn on the screen as it is, and as a plain plate (sRGB 46 grey, opaque) in every capture: `ext-image-copy-capture` and `wlr-screencopy`, shm and dmabuf, screenshots, recordings and casts alike. In a capture of an output the present pass puts the plate where the window's surfaces (its popups, decorations and views) were drawn in that frame, and over glass that read them, as the screen's colours blank them (`blank_rects`); a closing or resizing window's picture keeps being a plate (`CaptureState::note_secret` remembers its surfaces); a frame that draws a secret window away from its place (an animation other than its own window shader) or the lock's fading picture while a secret window is about is a plate whole. A capture of the secret window itself is all plate, without the painted cursor. At most 16 rectangles go to the pass; past that, the rest are joined into one (a plate too large hides more, never less). The pointer is drawn over the plates. Captures of the screen by limen's own debug socket (`screenshot`) show the screen as it is.

Being captured is known inside limen. A window shared on its own is told to the window manager (`limen_window_v1.cast`, capability `capture_marks`, once it enabled it): the number of live sessions of that window that have asked for a second frame, so a screen cast or a recording counts (also of a window that does not change, whose second frame waits for a change) and a single screenshot does not (`CaptureState::casts`); metator marks such a window (`[effects] shadow_cast`). Every capture, of a whole output or of one window, is told to the window manager as two numbers (`limen_window_manager_v1.screen_capture(outputs, windows)`, capability `capture_state`, once it enabled it), for the shell's indicator, which no look can hide (victi-session's manual, "Screen sharing"). `Limen::capture_shared()` counts one capture per client and source: ext-image-copy-capture sessions that have not stopped (not cursor sessions, which carry only the pointer) and wlr-screencopy frames not yet handed over (a region of an output counts as the output), into shared memory or dmabufs alike, of every client, the portal's, the shell's own screenshots and thumbnails and the look's recorder included. A capture counts from the moment it is asked for (the session made, the frame asked for) until `SHOWN_AFTER` (3 s) after it was last seen live, so a screenshot, which ends within a frame or two, is shown long enough to be seen; a client that disconnects has ended its captures, which count those 3 s more. A timer wakes the loop when the next ended capture stops counting; nothing wakes while there is none. Not counted: the debug socket's screenshots and recorded frames (off unless asked for; tests), and `limen_screen_colour_v1` (8 × 8 averages for a plugin, which the shell names in its own screen-sampling indicator). X11 programs that read other X11 windows through Xwayland's X server never reach limen. `Limen::capture_counts()` counts live sessions per output (by name) and per window, cursor sessions included, and wlr-screencopy clients that copied within the last second. The debug socket's `state` has both as `capture`: `{"shared": {"outputs": 1, "windows": 0}, "outputs": {"HEADLESS-1": 2}, "windows": {"3": 1}, "in_flight": 0, "dmabuf": true}`.

## The screen's colours

`limen_screen_colour_manager_v1` (limen-protocols, `protocol/screen_colour.rs`, `render/passes/sample.rs`) gives a trusted client each output as 8 × 8 average colours, the most a desktop shell's plugin may have (victi-shell's `screen_colour` grant). It is a privileged global (`security.rs`: not for a sandboxed client, nor one the `may_see` predicate refuses). A client asks with `get_watch` and hears `cells(output, 8, 8, rgb…)` for each output, once at once (the last values, if there are any) and then when they change; `output_removed` when one goes.

- **From the frames limen composes anyway.** After an output's frame is drawn and while someone watches, `screen_colour_frame` notes it; if 100 ms have passed since that output's last sample, one render pass averages the working image (linear light, before the present pass) into 64 × 64 blocks, each fragment a block's mean from bilinear taps at even pixel corners (2 × 2 means), copied into a 64 KiB buffer mapped without waiting (`map_async`, polled every millisecond while one is in flight). The CPU sums the blocks into 8 × 8 cells weighted by their pixels, in linear light, and sends them as sRGB bytes, only if they changed. A frame that comes sooner is not sampled; one timer samples the last one when its 100 ms are up, so the last state of a burst is never missed. That is per output, **for every watch together**: more watches never sample more.
- **Nothing for an idle screen.** No frame is drawn for sampling: an output that draws nothing gives nothing new, and its last values stand. While someone watches, a full-screen window is composed rather than scanned out directly, so that its frames reach the working image.
- **Counted as grey** (sRGB 128, linear 0.2159), pixel by pixel, before averaging, decided at sample time from the scene then (`screen_colour_blanks`): a window the window manager marked secret (`limen_window_v1.set_secret`, capability `secret_windows`), a window of `PROTECTED_APPS` (password, polkit and secret prompts, the portal's pickers), a layer surface that holds the keyboard exclusively, the lock's surfaces, a view of any of them, a surface the frame's list cannot place, and any glass whose blur reaches into one of those (its dependency area, `material::dependency_area`, grown until nothing more is added). Rectangles are grown to even pixels so that no 2 × 2 tap straddles their edge; past 32, the rest are joined into one.
- **Frames not sampled at all**: one with the screen's veil, the unlock's fade, a frozen picture of a window, or an animation that moves a window or layer that is counted grey (its picture is not where its surfaces are).
- **Nothing while locked**: no sample is taken and a result that comes back after the lock started is dropped; the watch hears nothing until a frame is drawn after the unlock.

`state.screen_colour` in the debug socket: `watches`, `samples` (taken), `sent`, `dropped`, `pass` (made), `polling`, `timers`, and the cost of the last sample: `record_us` (recording and submitting the pass), `sum_us` (reading the blocks and summing them), `latency_us` (from the frame to the numbers). Tests: `tests/clients/screen_colour.rs` (the cells against the frame with a secret window, a password prompt and an exclusive layer grey; a window marked secret later; glass over a secret window; an idle screen not sampled again; at most ten a second with eight watches and the last frame counted; nothing while locked; a flood of watches), the pass's unit tests (`cells_are_weighted_means_in_linear_light`, `blank_rectangles_grow_to_even_pixels_and_are_never_dropped`). Costs: [performance.md](performance.md).

## Tests

`tests/capture` (one target), against the headless compositor, from a capture client inside the test (`client.rs`):

- an output captured into shm (`XRGB8888`, `ARGB8888`) equals the screenshot byte for byte, with full damage, a normal transform and a presentation time on the monotonic clock; wlr-screencopy the same, and a region equals the cut-out screenshot;
- a window captured alone: its pixels where another window covers it on screen, its popup cut at its edge, its own size; a second window the same;
- glass on a window captured alone shows the background colour, not the red window behind it on screen;
- damage: no frame of an unchanged scene, a frame after a change; a window frame is not due when another window moves, and is when the window draws;
- cursors: painted only when asked, and then the screen's (an output capture with the cursor equal to the screenshot of an output that draws it, byte for byte; without it, the window under it; a window capture with the cursor equal to the screen's pixels there), a painted cursor that moves makes a frame due, cursor sessions on the output and on a window (`enter`, `position`, the theme's `hotspot`, `leave`) and the cursor image (the theme's, as the screen draws it; no new frame while it stays);
- clients that go away with frames waiting or in flight, a captured window that goes away (`stopped`, the toplevel closed), and capture going on after;
- 16 sessions from two clients on the output and on windows at once, every frame right, the counts and the debug state;
- buffers that do not fit (`buffer_constraints`), new constraints when a window resizes, `duplicate_frame`;
- the session locked by a real lock client (`tests/lock/client.rs`): a capture on the GPU when the lock request is handled fails and never touches its buffer, the window's capture is black (no session pixel), a window that changes while locked gives no new frame, and after the unlock the window is back; an output captured while locked shows only the lock surface (`ext-image-copy-capture` in `XRGB8888` and `ARGB8888`, `wlr-screencopy` whole, a region and with damage), and the session again after the unlock;
- two outputs, the second at scale 2 and turned by 90: each output's capture equals its own frame, with its transform; an output unplugged stops its session;
- secret windows (`secret_windows_are_plates_in_captures`): a window marked secret by the window manager and a password prompt (by its app id) are plates in an output capture (`XRGB8888`, `ARGB8888`, wlr-screencopy whole and a region) while the screenshot shows them, none of their pixels anywhere in the capture; a cast of the output keeps them plates frame after frame; a capture of the secret window alone is all plate; unmarked, the window shows again (the prompt stays a plate); with `hide_secret` off the capture equals the screenshot;
- the toplevel list follows the scene;
- grim (if installed): its picture of the output is the screenshot, and of a window (`-T` with the toplevel's identifier) the window alone;
- wf-recorder (if installed; wlr-screencopy with `copy_with_damage` and the cursor painted in) records raw `bgr0` frames: the first is the screen when it started, a later one the screen after a change, the cursor painted where the pointer is;
- on a GPU (`LIMEN_TEST_GPU=hardware`; skipped with a reason on lavapipe): the output captured into dmabufs of every offered format the test allocator can make, read back by importing them into a second Vulkan device, equal to the screenshot (byte for byte with an sRGB view; on the RTX 4060 all of them, 10-bit ones included); a buffer used for ten frames is imported once; a window into a dmabuf equals the window into shm; wlr-screencopy into a dmabuf; while locked, the output into a dmabuf through both protocols shows only the lock, a window into a dmabuf is black.

`LIMEN_CAPTURE_PICTURES=DIR` copies the glass pictures there.

## Not yet

- Copying only the damaged part into a client's shm buffer (the client's `damage_buffer` plus limen's damage would allow it; the whole buffer is written).
- Capturing a window together with its decorations, as an option.
