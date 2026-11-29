# limen

The VictiDE compositor: a Wayland compositor in Rust with its own wgpu renderer. It shows surfaces, moves them to targets set by the window manager, draws glass and other materials, and hands out frames. It holds no interface of its own.

- License: GPL-3.0
- Design: [docs/architecture.md](docs/architecture.md)
- Whole-DE design: `victi-session/docs/architecture.md`

## Status

Milestone 1, step 2: the window-manager protocol, motion and layer-shell, headless.

- Headless backend: one output (default 1280x720, scale 1) rendered into an offscreen texture, frames on demand, the last frame readable as RGBA and as PNG; a manual clock and injected keyboard and pointer events for tests.
- wgpu (Vulkan) renderer: shm import (`Argb8888`, `Xrgb8888`), compose in linear light into `Rgba16Float` with per-node position, box fitting, scale, opacity and rounded clip, present to 8-bit sRGB, no frame when nothing changed.
- Protocols through smithay 0.7: `wl_compositor`, `wl_subcompositor`, `wl_shm`, `xdg_wm_base` (toplevels, minimal popups), `xdg-decoration`, `wl_seat`, `wl_output`/`xdg-output`, `wp_presentation`, `zwlr_layer_shell_v1`, frame callbacks.
- `limen_window_management_v1` for the one window manager, on its own socket: the update sequence, the holds, windows, nodes with springs, timed and direct motion, decorations, shell surfaces, the output, layers, focus, key and pointer bindings, pointer operations. See [docs/architecture.md](docs/architecture.md#window-management).
- Without a window manager, windows are not shown; `--fallback-placement` puts windows no window manager placed into columns.
- A debug socket (`--debug-socket NAME`, off by default) for scenario tests and people: the scene as JSON, screenshots, injected keys and pointer. See [Debug socket](#debug-socket).
- Not yet: DRM/KMS, the nested backend, libinput, dmabuf, `limen_materials_v1` and the material pass, the session lock.

## Running

```
limen --backend headless --socket limen-0 --size 1280x720 --fallback-placement \
      --screenshot-on-exit /tmp/limen.png
WAYLAND_DISPLAY=limen-0 stub-client --window red=ff0000 --window blue=0000ff
WAYLAND_DISPLAY=limen-0 stub-client --layer bar=00ff00 --layer-anchor top,left,right \
      --layer-size 0x32 --layer-exclusive 32
```

The window manager connects to `limen-0-wm` (`--wm-socket NAME` to change it); limen prints both names at start (`WAYLAND_DISPLAY=`, `LIMEN_WM_DISPLAY=`).

`--backend drm` and `--backend nested` exit with "not implemented yet".

## Debug socket

`limen --debug-socket NAME` listens on a Unix socket (a name in `$XDG_RUNTIME_DIR`, or an absolute path). Whoever can connect can read the screen and type into every window, so it is off unless asked for and belongs in a private runtime directory. One request per line, one JSON line per reply (`{"ok":true,...}` or `{"ok":false,"error":"..."}`):

| Request | Reply / effect |
|---|---|
| `state` | the scene: output and usable area, windows (`rect` as drawn now, `target`, `content`, `visible`, `focused`, `stack`, ...), shell surfaces, layers (`rect`, `layer`, `exclusive_zone`, ...), the window manager (`bound`, `in_update`, `held`, `focus`), the pointer, the stacking order, and `settled` |
| `screenshot PATH` | the last rendered frame as PNG |
| `dump DIR` | `DIR/state.json` and `DIR/frame.png` |
| `key CODE press\|release` | a key by Linux code, through bindings and focus like a real keyboard |
| `pointer X Y`, `button CODE press\|release` | the pointer, likewise |

`settled` is true when nothing moves, every change has been rendered, the window manager is idle and nothing is held back for it: wait for it before comparing a picture. From a shell: `limen debug NAME state` sends one request and prints the reply. The end-to-end scenarios in `victi-session/tests/scenarios` are built on it.

## Tests

```
cargo test                            # software Vulkan (lavapipe)
LIMEN_TEST_GPU=hardware cargo test    # on the GPU
LIMEN_UPDATE_REFERENCES=1 cargo test  # rewrite tests/references/
```

Pictures from the scenario tests are written to `target/scenarios/`.
