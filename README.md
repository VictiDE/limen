# limen

The VictiDE compositor: a Wayland compositor in Rust with its own wgpu renderer. It shows surfaces, moves them to targets set by the window manager, draws glass and other materials, and hands out frames. It holds no interface of its own.

- License: GPL-3.0-only (as every Cargo.toml says)
- Design: [docs/architecture.md](docs/architecture.md)
- Whole-DE design: `victi-session/docs/architecture.md`

## Status

Milestone 1: the window-manager protocol, motion, layer-shell and materials, on the headless, nested and DRM backends.

- Several outputs in one logical space, each with its own mode, fractional scale, transform (all eight), position, usable area, frame clock and render state; surfaces on several outputs drawn on each at its scale; glass across a seam; motion sampled at each output's presentation time; `[[output]]` settings applied live, outputs without a position placed left to right; `wlr-output-management` for `wlr-randr`, `kanshi`, `wdisplays`; `wlr-gamma-control` for night light (`wlsunset`, `gammastep`: the ramp goes to the CRTC's `GAMMA_LUT`, kept across modesets and VT switches, left out of screenshots and captures; see [docs/color.md](docs/color.md#night-light-gamma-ramps-after-the-encoding)); monitors powered off (`wlr-output-power-management`, for the lock daemon's idle timeout and `wlopm`) until the next input, without leaving the layout; a laptop's panel off while the lid is closed and another monitor is on. See [docs/architecture.md](docs/architecture.md#outputs) and [docs/drm.md](docs/drm.md#power-the-lid-and-variable-refresh).
- Headless backend: one or more outputs (`--outputs 1280x720,1920x1080@1.5`; default one of 1280x720, scale 1) rendered into offscreen textures, added, removed and changed while running from tests and the debug socket, frames on demand, the last frame readable as RGBA and as PNG; a manual clock and injected keyboard and pointer events for tests.
- wgpu (Vulkan) renderer: shm import (`Argb8888`, `Xrgb8888`), compose in linear light into `Rgba16Float` with per-node position, box fitting, scale, opacity and rounded clip, present to 8-bit sRGB, no frame when nothing changed.
- Damage tracking: a frame repaints only the pixels that changed (per surface, from clients' buffer damage and from what moved), glass spreading it exactly as far as its blur reaches, what opaque surfaces hide skipped, glass captures kept or updated where their backdrop changed, captures and the nested host told what changed; byte for byte what a full repaint gives (`LIMEN_VERIFY_DAMAGE=1` checks every frame). Numbers and how to measure them: [docs/performance.md](docs/performance.md).
- dmabuf import without copies (`zwp_linux_dmabuf_v1` version 5 with default feedback): the formats and modifiers are what the Vulkan device can import (`ARGB8888`, `XRGB8888`, `ABGR8888`, `XBGR8888`, `ABGR2101010`, `XBGR2101010`); one import per `wl_buffer`; buffers released only after the GPU has read them; explicit sync (`linux-drm-syncobj-v1`). Not offered on a device without a DRM node (lavapipe). See [docs/architecture.md](docs/architecture.md#client-buffers).
- The client protocols real programs need (table below; details in [docs/architecture.md](docs/architecture.md#client-protocols)): viewports and fractional scale drawn pixel for pixel, buffer transforms, input regions in hit testing, popups placed against the usable area with grabs (nested ones on layer surfaces too: a panel's submenus), the pointer's surface picked again when what is under a still pointer changes, clipboard, primary selection, drag and drop, clipboard managers, pointer lock and relative motion, gestures, touch, input methods (fcitx5), cursor shapes and xcursor themes (the cursor is part of the frame), dialogs, icons, xdg-foreign, security contexts (Flatpak) hiding privileged globals (session lock, layer-shell, data control, input method, virtual keyboard, capture, output management, gamma, output power; the table is in docs/architecture.md). Checked with foot, kitty, GTK 4 (zenity), Qt 6 (Qt Designer, Dolphin), Firefox, mpv, vkcube, eglgears, fcitx5, wl-copy/wl-paste, and X11 programs (xterm, xmessage, glxgears) through xwayland-satellite.
- X11 programs: `--xwayland` starts `xwayland-satellite` and prints `DISPLAY=:N`.
- Settings: `limen.toml` (victi-config) from `$XDG_CONFIG_HOME/victi`, watched and applied live where safe (keymap, repeat, libinput, cursor, output scale, motion, blur limit, whether clients' material shaders are allowed: `[render] material_shaders`, default `true`); flags win.
- Bars and taskbars of other projects: `wlr-foreign-toplevel-management` and `ext-workspace-v1` fed by the window manager (`limen_workspace_v1`, the minimized state, `taskbar_request`: capabilities `workspaces` and `toplevel_management` within the sixth revision), each output's transform and modes for the window manager (`output_details`), and `limen_pointer_position_v1` for trusted clients that need the pointer anywhere; `stub-client --watch toplevels,workspaces,pointer` lists what such a client sees. See [docs/architecture.md](docs/architecture.md#client-protocols).
- `limen_window_management_v1` (sixth revision) for the one window manager, handed in by the session launcher over its channel (`--launcher-fd`, no window-manager socket then) or, standalone, on a socket of its own: the update sequence, the holds, windows, nodes with springs, timed and direct motion, decorations, shell surfaces, each output (with its connector name and identity, and `removed`), layers, focus, key and pointer bindings, pointer operations, the take-over of a window manager that binds later (windows in stacking order, what is kept of each node, the focused window), the window under the pointer (focus follows mouse), activation (`xdg-activation-v1`) and urgency, and popups of the window manager's decorations and shell surfaces. See [docs/architecture.md](docs/architecture.md#window-management).
- Without a window manager, new windows are handled by a fallback policy: not shown until a window manager places them, or, with `--fallback-placement`, put into columns.
- A debug socket (`--debug-socket NAME`, off by default) for scenario tests and people: the scene as JSON, screenshots, injected keys and pointer. See [Debug socket](#debug-socket).
- Materials: `limen_materials_v1` and `ext-background-effect-v1`, on any surface: windows and their subsurfaces and popups, decorations, shell surfaces, layer surfaces. Regions are fractional rounded rectangles with an opacity of their own; from version 4, regions of one surface can be a group drawn as one glass, melted with concave fillets (a panel flowing out of a bar island). Glass is drawn under its surface in the same frame: blur at each region's own Gaussian σ (a half-octave ladder built once per capture), refraction through a rounded bevel, frost, the backdrop's tone (saturation and vibrance, a luminance ceiling and floor that keep text on light glass readable over a white window: protocol version 3), tint, rim light, rounded corners; glass on glass. Glass follows its node: position, box fitting, scale, opacity, clip, show and hide, stacking; region changes are held with the buffer they were committed with. High contrast (`--high-contrast`, `high_contrast` in the shared `victi.toml`, followed live, or `Limen::set_high_contrast`) draws every region as an opaque fill of one colour (`#202020`), which clients are told. From version 5 a region can be drawn by the client's own WGSL shader with the backdrop (liquid distortion, halftone, grainy frost, glass of any shape): sandboxed clients are refused, loops and backdrop reads are limited, a GPU-time watchdog switches slow shaders off, and the region falls back to the built-in glass whenever its shader is not used ([docs/material-shaders.md](docs/material-shaders.md), examples in `examples/materials/`). See [docs/architecture.md](docs/architecture.md#materials).
- Effects over windows, for the window manager only (capability `window_effects` of `limen_window_management_v1`): rounded corners that clip the window and its subsurfaces, a shadow, blur behind a translucent window, dim, tint, saturation and brightness, and a window shader in WGSL with the limits and watchdog of material shaders. Off unless the window manager asks; never on a window captured alone, never while locked; an effect at rest draws nothing, and a window without one is drawn and scanned out as before ([docs/window-effects.md](docs/window-effects.md)).
- DRM backend (`--backend drm`): a session on a VT through libseat, every connected monitor with atomic KMS, scan-out images allocated with Vulkan (GBM as fallback) and drawn by the normal pipeline, `IN_FENCE_FD` sync files, page-flip timing, VT switches (Ctrl+Alt+Fn), hotplug, libinput keyboard, pointer and touchpad, the cursor composed into the frame, or with `LIMEN_CURSOR_PLANE=on` (or `--drm-cursor-plane`) on the CRTC's cursor plane (CPU-filled buffers; composed where the plane cannot show it; off by default until it has run on a display, see [docs/drm.md](docs/drm.md#the-cursor-plane)). It has run on real hardware (RTX 4060, Samsung G40B over HDMI): 8-bit scan-out at 60 Hz and 10-bit at 60 Hz and 240 Hz, a whole VictiDE session on a tty (window manager, shell, xwayland-satellite, a VT switch away and back), and a login through a display manager (SDDM); what those runs proved and what is still unproven (several monitors, direct scan-out, the cursor plane, VRR) is in [docs/drm.md](docs/drm.md#what-the-real-runs-proved-2026-11-29). `--drm-probe` reports what it would do without taking the screen.
- Session launcher channel (`--launcher-fd N`): the launcher hands in the window manager's and the lock program's connections, hears back which it took and when the session locks and unlocks, and limen stops with status 4 when the launcher goes (not while locked). `limen --version` and `limen --features` (one optional feature per line, status 0) are for launchers to probe. The lock state is also written to a file at every lock and unlock (`LIMEN_STATE_FILE=`), so it can be read however limen ended. See [docs/lock-security.md](docs/lock-security.md).
- Session lock (`ext-session-lock-v1`): while locked only lock surfaces are drawn, on black, in every frame; `locked` once such a frame is on screen; input only to the lock; only the lock that holds the session can unlock; the session stays locked and black if the lock client dies, and only the session launcher's next lock program (`--launcher-fd`; standalone: any unsandboxed client, never a sandboxed one) can take over, unlocking only after a key was typed into it; the window manager hears `session_locked`/`session_unlocked`. `ext-idle-notify-v1` and idle inhibitors. See [docs/architecture.md](docs/architecture.md#the-session-lock); the lock program is `victi-lock` in `victi-shell/lock`.
- Screen capture: `ext-image-copy-capture-v1` with `ext-image-capture-source-v1` (outputs, and windows through `ext-foreign-toplevel-list-v1`) and `wlr-screencopy-unstable-v1`; shm with one readback, dmabufs drawn in place on the GPU, damage, presentation time, cursors painted in or as cursor sessions; a window captured alone, its glass over the empty desktop; never blocking the loop on the GPU. An output's capture equals its screenshot byte for byte. grim works against it; `victi-portal` turns it into PipeWire streams. See [docs/capture.md](docs/capture.md).
- Nested backend (`--backend nested`, the default inside a Wayland session): limen as one window in another Wayland compositor. Frames through Vulkan's Wayland WSI (`wl_shm` as the fallback), paced by the host's frame callbacks; the window's size and fractional scale are the output's mode and scale; the host's keyboard (with its keymap) and pointer go into limen's input path; Ctrl+Alt+G grabs the host's input (shortcuts inhibited, pointer confined) so Super bindings reach limen. Tested inside limen, KWin and niri, on lavapipe and the RTX 4060. See [docs/nested.md](docs/nested.md).

### Served protocols

| Global | Version |
|---|---|
| `wl_compositor` / `wl_subcompositor` | 6 / 1 |
| `wl_fixes` (`destroy_registry`) | 1 |
| `wl_shm` | 2 |
| `zwp_linux_dmabuf_v1` / `wp_linux_drm_syncobj_manager_v1` (GPU with a DRM node) | 5 / 1 |
| `wl_output` (one per output) / `zxdg_output_manager_v1` / `wp_presentation` | 4 / 3 / 2 |
| `zwlr_output_manager_v1` (not for sandboxed clients) | 4 |
| `zwlr_gamma_control_manager_v1` (night light; not for sandboxed clients) | 1 |
| `zwlr_output_power_manager_v1` (monitors off; not for sandboxed clients) | 1 |
| `wl_seat` (keyboard, pointer, touch) | 9 |
| `xdg_wm_base` / `zxdg_decoration_manager_v1` | 6 / 1 |
| `zwlr_layer_shell_v1` | 4 |
| `xdg_activation_v1` | 1 |
| `wp_viewporter` / `wp_fractional_scale_manager_v1` | 1 / 1 |
| `wp_single_pixel_buffer_manager_v1` / `wp_alpha_modifier_v1` | 1 / 1 |
| `wp_content_type_manager_v1` / `wp_tearing_control_manager_v1` | 1 / 1 |
| `wp_cursor_shape_manager_v1` | 2 |
| `wl_data_device_manager` / `zwp_primary_selection_device_manager_v1` | 3 / 1 |
| `zwlr_data_control_manager_v1` / `ext_data_control_manager_v1` (not for sandboxed clients) | 2 / 1 |
| `zwp_pointer_constraints_v1` / `zwp_relative_pointer_manager_v1` / `zwp_pointer_gestures_v1` | 1 / 1 / 3 |
| `zwp_keyboard_shortcuts_inhibit_manager_v1` | 1 |
| `zwp_text_input_manager_v3` | 1 |
| `zwp_input_method_manager_v2` / `zwp_virtual_keyboard_manager_v1` (not for sandboxed clients) | 1 / 1 |
| `xdg_wm_dialog_v1` / `xdg_toplevel_icon_manager_v1` / `xdg_system_bell_v1` | 1 / 1 / 1 |
| `zxdg_exporter_v2` / `zxdg_importer_v2` | 1 / 1 |
| `wp_security_context_manager_v1` (not for sandboxed clients) | 1 |
| `limen_material_manager_v1` / `ext_background_effect_manager_v1` | 5 (4, without material shaders, to clients that connect while `limen.toml` `[render] material_shaders = false`) / 1 |
| `limen_window_manager_v1` (window manager's socket only) | 6 (the protocol's revision; another is refused with `revision`) |
| `zwlr_foreign_toplevel_manager_v1` (taskbars: the windows, fed with the window manager's states, requests passed to it; not for sandboxed clients) | 3 |
| `ext_workspace_manager_v1` (bars: the window manager's workspaces, requests passed to it; not for sandboxed clients) | 1 |
| `limen_pointer_position_manager_v1` (the pointer anywhere, at most once a frame and only on moves; not for sandboxed clients) | 1 |

## Running

```
limen --backend headless --socket limen-0 --size 1280x720 --fallback-placement \
      --screenshot-on-exit "$XDG_RUNTIME_DIR/limen.png"
WAYLAND_DISPLAY=limen-0 stub-client --window red=ff0000 --window blue=0000ff
WAYLAND_DISPLAY=limen-0 stub-client --layer bar=00ff00 --layer-anchor top,left,right \
      --layer-size 0x32 --layer-exclusive 32
```

The window manager connects to `limen-0-wm` (`--wm-socket NAME` to change it); limen prints both names at start (`WAYLAND_DISPLAY=`, `LIMEN_WM_DISPLAY=`).

Glass from the stub client: a transparent window or layer surface with a region (see `tools/stub-client/main.rs` for every key):

```
WAYLAND_DISPLAY=limen-0 stub-client --window back=000000 --pattern showcase \
    --window glass=00000000 --material 'rect=40,40,400,240;radius=24;blur=20;refraction=12,24;tint=ffffff,0.1;rim=0.5,1.5'
WAYLAND_DISPLAY=limen-0 stub-client --layer bar=00000000 --layer-anchor top,left,right \
    --layer-size 0x40 --layer-exclusive 40 --material 'rect=0,0,1280,40;blur=24;tint=ffffff,0.08'
```

Every buffer from the GPU instead of wl_shm (a dmabuf allocated and filled with Vulkan; on a GPU, not lavapipe):

```
WAYLAND_DISPLAY=limen-0 stub-client --window red=ff0000 --dmabuf [--dmabuf-format AB24]
```

`--no-dmabuf` and `--no-explicit-sync` leave the dmabuf and syncobj globals out.

As a window on your desktop, inside any Wayland session (see [docs/nested.md](docs/nested.md#try-it-on-your-desktop); Ctrl+Alt+G grabs and releases the keyboard and pointer, closing the window stops limen):

```
limen --backend nested --socket limen-nested --fallback-placement
WAYLAND_DISPLAY=limen-nested stub-client --window red=ff0000 --window blue=0000ff
```

Without `--backend`, limen runs nested when `WAYLAND_DISPLAY` is set and on DRM otherwise; tests and the session launcher always name the backend.

On a real console (a VT login, not ssh, not inside another compositor), see [docs/drm.md](docs/drm.md) first:

```
limen --drm-probe                                   # safe anywhere: reads, never takes the screen
limen --backend drm --socket limen-0 --fallback-placement
```

Ctrl+Alt+F1..F12 switch VTs, Ctrl+Alt+Backspace stops limen (not while the session is locked).

## Debug socket

`limen --debug-socket NAME` listens on a Unix socket (a name in `$XDG_RUNTIME_DIR`, or an absolute path; one past the 107 bytes a socket address holds is bound and reached through its directory, `src/sockpath.rs`, so a long runtime directory works; the Wayland socket cannot be, since clients reach it by its path, and one too long is refused at start with the path and the limit). Whoever can connect can read the screen and type into every window, so it is off unless asked for, and limen enforces the rest: the socket's directory must be the user's own with mode 0700, the socket is mode 0600, a peer of another uid is refused, a request line is at most 64 KiB, and a client that does not read its replies is dropped after 2 s. Screenshots and dumps it writes are mode 0600. One request per line, one JSON line per reply (`{"ok":true,...}` or `{"ok":false,"error":"..."}`):

| Request | Reply / effect |
|---|---|
| `state` | the scene: the outputs (`outputs`: area, scale, transform, mode, usable area, identity; `output` is the primary one) and the layout's bounds, windows (`rect` as drawn now, `target`, `content`, `visible`, `focused`, `stack`, ...), shell surfaces, layers (`rect`, `layer`, `exclusive_zone`, ...), each surface's committed material regions (`glass`: `rect`, `opacity`), the window manager (`bound`, `in_update`, `held`, `focus`), the pointer, the stacking order, `high_contrast`, live captures per output and window (`capture`), the session lock (`locked`, `confirmed`, `client`, `surfaces`), the GPU (`gpu`: the device and its recovery, `memory` for the card out of memory, `objects` with limen's own GPU objects and bytes and the allocator's blocks), every client with its live objects (`clients`: `id`, `pid`, `role`, `objects` in all and `interfaces`, the ten with the most as `[name, count]`, counted when asked), the process's heap (`memory`, as the `memory` request), and `settled` |
| `screenshot PATH [OUTPUT]` | the last rendered frame of the primary output (or of OUTPUT) as PNG |
| `screenshot-layout PATH [SCALE]` | every output's last frame, upright, at its place in one PNG |
| `screenshot-displayed PATH [OUTPUT]` | as `screenshot`, through the output's gamma ramp (night light): what the monitor shows |
| `output-add SPEC`, `output-remove NAME`, `output-set NAME SPEC` | headless: plug an output in (`WIDTHxHEIGHT[@SCALE][+X+Y][:key=value]...`), unplug it, change it |
| `power off\|on [OUTPUT]` | every output (or the one named) powered off until the next input, or on again; `state`'s `power` says which are off |
| `dump DIR` | `DIR/state.json` and `DIR/frame.png` |
| `key CODE press\|release` | a key by Linux code, through bindings and focus like a real keyboard |
| `pointer X Y`, `button CODE press\|release` | the pointer, likewise |
| `motion DX DY` | moves the pointer by a delta, as a mouse does (relative motion, pointer constraints) |
| `scroll DX DY` | scrolls by DX, DY logical pixels (a finger on a touchpad) |
| `scroll stop` | the fingers lifted: `axis_stop` on both axes, source finger (where a client's kinetic scrolling begins) |
| `axis vertical\|horizontal VALUE [v120 N]` | a mouse wheel: VALUE logical pixels on one axis, with N 120ths of a notch (default: 120 per 15 pixels, rounded) |
| `wakes` | what woke limen and asked it for frames, as counters that only grow (read twice and compare; `src/wakes.rs`): `woke`, each dispatch of an event source of limen's own by name (`loop` every round of the event loop, `clients` the clients' sockets, `frame-sweep`, `output-frame`, `retire-timer`, `debug`, ...); `frames_asked_by`, frames asked for by the place in limen's code that asked (`file:line`); `clients`, each client's `commits`, those with frame callbacks (`frame_asks`) and its commits by surface role (`by_role`, `subsurface (sync)` for one waiting for its parent); `outputs`, each output's frames and whether it presents; `armed`, the timers and waits that are set now (buffers waiting for the GPU, the frame callback sweep, a capture's poll, motion) |
| `memory [trim]` | the process's heap (`state`'s `memory`): malloc's bytes in use, free in its arenas, mapped on their own, the arenas' total and count, the bytes Rust holds (`rust_live`, apart from the Vulkan driver's and other C libraries'), and the shm upload buffer among them; with `trim`, after letting go of every output's glass ladder and animation layers (made again when needed) and giving malloc's free pages back ([docs/memory.md](docs/memory.md)) |
| `gpu-memory [table]` | limen's GPU memory item by item: every texture and buffer in wgpu's allocator by kind (output, material, effects, surface, cursor, capture, scanout, renderer, verify, debug), owner (an output, a window's surface, a capture), purpose, format, size and mips; the allocator's blocks (reserved, used, the largest free range); what limen allocated outside it (scan-out images) and the clients' dmabufs it reads (counted apart: theirs); totals by kind. JSON, or with `table` text (`limen debug NAME gpu-memory table` prints it as text). `SIGUSR2` writes the same next to the Wayland socket, as `SOCKET.gpu-memory.txt` and `.json`, for a session without a debug socket ([docs/memory.md](docs/memory.md), "GPU memory") |
| `record-frames`, `recorded-frames DIR` | from now on keep every rendered frame (read back; slow); write the kept ones as PNGs with whether each was made while locked (tests of the lock) |
| `test-lose-gpu now\|submit`, `test-panic`, `switch lid closed\|open`, `switch tablet-mode on\|off` | only with `LIMEN_TEST_HOOKS=1` in limen's environment: the GPU device is lost now or at its next submission (tests of device loss, `docs/gpu-errors.md`; `state`'s `gpu` shows the recovery); limen panics outside any client's requests (tests of its exit status); the laptop lid's or a convertible's tablet-mode switch, as libinput sends it (the window manager hears it) |
| `test-alloc-fail import\|blur\|frame\|capture N` | only with `LIMEN_TEST_HOOKS=1`: the next N allocations of that class (a client buffer's texture, a glass capture's images, a frame's working image, a screen capture's images) report that the card is out of memory, so that what limen does then can be tested on any device (`docs/gpu-errors.md`, "The card out of memory"); 0 ends it. `state`'s `gpu.memory` counts what was refused |
| `test-withhold-global NAME on\|off` | only with `LIMEN_TEST_HOOKS=1`: the privileged global NAME (`zwlr_output_manager_v1`, `zwlr_gamma_control_manager_v1`, `zwlr_output_power_manager_v1`, `zwlr_layer_shell_v1`, the capture, data control, input method and session lock managers: `protocol::security::WITHHOLDABLE`) is not offered to clients that connect from now on (`on`), or offered again (`off`); clients already connected keep what they saw. For tests of programs without that protocol (victi-settings without output management). The reply lists what is withheld |

`settled` is true when nothing moves, every change has been rendered, the window manager is idle and nothing is held back for it: wait for it before comparing a picture. From a shell: `limen debug NAME state` sends one request and prints the reply. The end-to-end scenarios in `victi-session/tests/scenarios` are built on it.

## Tests

```
cargo test                            # software Vulkan (lavapipe)
LIMEN_TEST_GPU=hardware cargo test    # on the GPU (the dmabuf tests need it)
LIMEN_TEST_GPU=hardware LIMEN_SCAENA=.../scaena LIMEN_SCENES=.../victi-shell \
    cargo test --test dmabuf scaena  # a real client: scaena's bar in its own dmabufs
LIMEN_UPDATE_REFERENCES=1 cargo test  # rewrite tests/references/
LIMEN_TEST_GPU=hardware cargo test --release --test materials -- --ignored --nocapture bench
```

On the GPU every test process shares its devices among its tests (opening and destroying devices while other tests use theirs deadlocks the NVIDIA driver, see [the notes]); a device that cannot be opened because other processes fill the video memory is waited for up to 60 s, then the test fails with `OUT OF VIDEO MEMORY`. A test process that makes no progress for 90 s (`LIMEN_TEST_WATCHDOG` seconds) prints every thread's backtrace and is killed.

Pictures from the scenario, materials and dmabuf tests are written to `target/scenarios/`; glass showcase pictures (1920x1080) to `target/showcase/`: `glass.png` (every material), `desktop.png` (a glass bar over two windows placed by a window manager, one with a glass frame).
