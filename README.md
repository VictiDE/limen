# limen

The VictiDE compositor: a Wayland compositor in Rust with its own wgpu renderer. It shows surfaces, moves them to targets set by the window manager, draws glass and other materials, and hands out frames. It holds no interface of its own.

- License: GPL-3.0
- Design: [docs/architecture.md](docs/architecture.md)
- Whole-DE design: `victi-session/docs/architecture.md`

## Status

Milestone 1, step 1: the headless compositor.

- Headless backend: one output (default 1280x720, scale 1) rendered into an offscreen texture, frames on demand, the last frame readable as RGBA and as PNG.
- wgpu (Vulkan) renderer: shm import (`Argb8888`, `Xrgb8888`), compose in linear light into `Rgba16Float`, present to 8-bit sRGB, no frame when nothing changed.
- Protocols through smithay 0.7: `wl_compositor`, `wl_subcompositor`, `wl_shm`, `xdg_wm_base` (toplevels, minimal popups), `xdg-decoration` (always server-side), `wl_seat` (no devices), `wl_output`/`xdg-output`, `wp_presentation`, frame callbacks.
- Window placement is a temporary built-in column layout, until `limen_window_management_v1` exists.
- Not yet: DRM/KMS, the nested backend, input devices, dmabuf, `layer-shell`, the `limen_*` protocols, materials, motion, the session lock.

## Running

```
limen --backend headless --socket limen-0 --size 1280x720 --screenshot-on-exit /tmp/limen.png
WAYLAND_DISPLAY=limen-0 stub-client --window red=ff0000 --window blue=0000ff
```

`--backend drm` and `--backend nested` exit with "not implemented yet".

## Tests

```
cargo test                            # software Vulkan (lavapipe)
LIMEN_TEST_GPU=hardware cargo test    # on the GPU
LIMEN_UPDATE_REFERENCES=1 cargo test  # rewrite tests/references/
```

Pictures from the scenario tests are written to `target/scenarios/`.
