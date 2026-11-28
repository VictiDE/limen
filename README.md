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

## Tests

```
cargo test                            # software Vulkan (lavapipe)
LIMEN_TEST_GPU=hardware cargo test    # on the GPU
LIMEN_UPDATE_REFERENCES=1 cargo test  # rewrite tests/references/
```

Pictures from the scenario tests are written to `target/scenarios/`.
