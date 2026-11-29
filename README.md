# limen

The VictiDE compositor: a Wayland compositor in Rust with its own wgpu renderer. It shows surfaces, moves them to targets set by the window manager, draws glass and other materials, and hands out frames. It holds no interface of its own.

- License: GPL-3.0
- Design: [docs/architecture.md](docs/architecture.md)
- Whole-DE design: `victi-session/docs/architecture.md`

## Status

Milestone 1: the window-manager protocol, motion, layer-shell and materials, headless.

- Headless backend: one output (default 1280x720, scale 1) rendered into an offscreen texture, frames on demand, the last frame readable as RGBA and as PNG; a manual clock and injected keyboard and pointer events for tests.
- wgpu (Vulkan) renderer: shm import (`Argb8888`, `Xrgb8888`), compose in linear light into `Rgba16Float` with per-node position, box fitting, scale, opacity and rounded clip, present to 8-bit sRGB, no frame when nothing changed.
- dmabuf import without copies (`zwp_linux_dmabuf_v1` version 5 with default feedback): the formats and modifiers are what the Vulkan device can import (`ARGB8888`, `XRGB8888`, `ABGR8888`, `XBGR8888`, `ABGR2101010`, `XBGR2101010`); one import per `wl_buffer`; buffers released only after the GPU has read them; explicit sync (`linux-drm-syncobj-v1`). Not offered on a device without a DRM node (lavapipe). See [docs/architecture.md](docs/architecture.md#client-buffers).
- Protocols through smithay 0.7: `wl_compositor`, `wl_subcompositor`, `wl_shm`, `xdg_wm_base` (toplevels, minimal popups), `xdg-decoration`, `wl_seat`, `wl_output`/`xdg-output`, `wp_presentation`, `zwlr_layer_shell_v1`, `ext_session_lock_manager_v1`, `ext_idle_notifier_v1`, `zwp_idle_inhibit_manager_v1`, frame callbacks.
- `limen_window_management_v1` for the one window manager, on its own socket: the update sequence, the holds, windows, nodes with springs, timed and direct motion, decorations, shell surfaces, the output (with its connector name and identity), layers, focus, key and pointer bindings, pointer operations, the take-over of a window manager that binds later (windows in stacking order, what is kept of each node, the focused window), the window under the pointer (focus follows mouse), activation (`xdg-activation-v1`) and urgency, and popups of the window manager's decorations and shell surfaces. See [docs/architecture.md](docs/architecture.md#window-management).
- Without a window manager, new windows are handled by a fallback policy: not shown until a window manager places them, or, with `--fallback-placement`, put into columns.
- A debug socket (`--debug-socket NAME`, off by default) for scenario tests and people: the scene as JSON, screenshots, injected keys and pointer. See [Debug socket](#debug-socket).
- Materials: `limen_materials_v1` and `ext-background-effect-v1`, on any surface: windows and their subsurfaces and popups, decorations, shell surfaces, layer surfaces. Regions are fractional rounded rectangles with an opacity of their own. Glass is drawn under its surface in the same frame: blur at each region's own Gaussian σ (a half-octave ladder built once per capture), refraction through a rounded bevel, frost, tint, rim light, rounded corners; glass on glass. Glass follows its node: position, box fitting, scale, opacity, clip, show and hide, stacking; region changes are held with the buffer they were committed with. High contrast (`--high-contrast`, or `Limen::set_high_contrast` live) draws every region as an opaque fill of one colour (`#202020`), which clients are told. See [docs/architecture.md](docs/architecture.md#materials).
- DRM backend (`--backend drm`): a session on a VT through libseat, one monitor with atomic KMS, scan-out images allocated with Vulkan (GBM as fallback) and drawn by the normal pipeline, `IN_FENCE_FD` sync files, page-flip timing, VT switches (Ctrl+Alt+Fn), hotplug, libinput keyboard, pointer and touchpad, a software cursor. Its GPU side is proven on the RTX 4060 without a display; the first run on the display is still to be done. `--drm-probe` reports what it would do without taking the screen. See [docs/drm.md](docs/drm.md).
- Session lock (`ext-session-lock-v1`): while locked only lock surfaces are drawn, on black, in every frame; `locked` once such a frame is on screen; input only to the lock; only the lock that holds the session can unlock; the session stays locked and black if the lock client dies, and a new one can take over; the window manager hears `session_locked`/`session_unlocked`. `ext-idle-notify-v1` and idle inhibitors. See [docs/architecture.md](docs/architecture.md#the-session-lock); the lock program is `victi-lock` in `victi-shell/lock`.
- Screen capture: `ext-image-copy-capture-v1` with `ext-image-capture-source-v1` (outputs, and windows through `ext-foreign-toplevel-list-v1`) and `wlr-screencopy-unstable-v1`; shm with one readback, dmabufs drawn in place on the GPU, damage, presentation time, cursors painted in or as cursor sessions; a window captured alone, its glass over the empty desktop; never blocking the loop on the GPU. An output's capture equals its screenshot byte for byte. grim works against it; `victi-portal` turns it into PipeWire streams. See [docs/capture.md](docs/capture.md).
- Nested backend (`--backend nested`, the default inside a Wayland session): limen as one window in another Wayland compositor. Frames through Vulkan's Wayland WSI (`wl_shm` as the fallback), paced by the host's frame callbacks; the window's size and fractional scale are the output's mode and scale; the host's keyboard (with its keymap) and pointer go into limen's input path; Ctrl+Alt+G grabs the host's input (shortcuts inhibited, pointer confined) so Super bindings reach limen. Tested inside limen, KWin and niri, on lavapipe and the RTX 4060. See [docs/nested.md](docs/nested.md).

## Running

```
limen --backend headless --socket limen-0 --size 1280x720 --fallback-placement \
      --screenshot-on-exit /tmp/limen.png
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

`limen --debug-socket NAME` listens on a Unix socket (a name in `$XDG_RUNTIME_DIR`, or an absolute path). Whoever can connect can read the screen and type into every window, so it is off unless asked for and belongs in a private runtime directory. One request per line, one JSON line per reply (`{"ok":true,...}` or `{"ok":false,"error":"..."}`):

| Request | Reply / effect |
|---|---|
| `state` | the scene: output and usable area, windows (`rect` as drawn now, `target`, `content`, `visible`, `focused`, `stack`, ...), shell surfaces, layers (`rect`, `layer`, `exclusive_zone`, ...), each surface's committed material regions (`glass`: `rect`, `opacity`), the window manager (`bound`, `in_update`, `held`, `focus`), the pointer, the stacking order, `high_contrast`, live captures per output and window (`capture`), the session lock (`locked`, `confirmed`, `client`, `surfaces`), and `settled` |
| `screenshot PATH` | the last rendered frame as PNG |
| `dump DIR` | `DIR/state.json` and `DIR/frame.png` |
| `key CODE press\|release` | a key by Linux code, through bindings and focus like a real keyboard |
| `pointer X Y`, `button CODE press\|release` | the pointer, likewise |
| `record-frames`, `recorded-frames DIR` | from now on keep every rendered frame (read back; slow); write the kept ones as PNGs with whether each was made while locked (tests of the lock) |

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
