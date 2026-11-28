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
- Materials: `limen_materials_v1` and `ext-background-effect-v1`. Glass is drawn under surfaces in the same frame: blur at each region's own Gaussian σ (a half-octave ladder built once per capture), refraction through a rounded bevel, frost, tint, rim light, rounded corners; glass on glass; high contrast (`--high-contrast`, or `Limen::set_high_contrast` live) draws opaque fills. See the Materials section of the architecture document.
- Not yet: DRM/KMS, the nested backend, input devices, dmabuf, `layer-shell`, `limen_window_management_v1`, motion, the session lock.

## Running

```
limen --backend headless --socket limen-0 --size 1280x720 --screenshot-on-exit /tmp/limen.png
WAYLAND_DISPLAY=limen-0 stub-client --window red=ff0000 --window blue=0000ff
```

Glass from the stub client: a transparent window with a region (see `tools/stub-client/main.rs` for every key):

```
WAYLAND_DISPLAY=limen-0 stub-client --window back=000000 --pattern showcase \
    --window glass=00000000 --material 'rect=40,40,400,240;radius=24;blur=20;refraction=12,24;tint=ffffff,0.1;rim=0.5,1.5'
```

`--backend drm` and `--backend nested` exit with "not implemented yet".

## Tests

```
cargo test                            # software Vulkan (lavapipe)
LIMEN_TEST_GPU=hardware cargo test    # on the GPU
LIMEN_UPDATE_REFERENCES=1 cargo test  # rewrite tests/references/
LIMEN_TEST_GPU=hardware cargo test --release --test materials -- --ignored --nocapture bench
```

Pictures from the scenario tests are written to `target/scenarios/`; glass showcase pictures (1920x1080) to `target/showcase/`.
