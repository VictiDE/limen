<p align="center">
  <img src="docs/pictures/victide-logo.svg" alt="VictiDE logo" height="112">
</p>

<h1 align="center">limen</h1>

<p align="center">The VictiDE compositor: Wayland, its own wgpu renderer, glass materials.</p>

limen is the compositor of VictiDE, a Wayland desktop environment written in Rust. It owns the screen and the input devices, runs Wayland clients, draws everything with a renderer of its own (including glass: blur, refraction, tint), and moves windows to the places a window manager asks for. It has no interface and no window policy of its own: where windows go is decided by one separate program, [metator](https://github.com/VictiDE/metator), over a protocol defined in [limen-protocols](https://github.com/VictiDE/limen-protocols).

```mermaid
flowchart TD
    victi_session["victi-session<br/>launcher: starts the parts, keeps them running"]
    apps["applications<br/>X11 programs through xwayland-satellite"]
    limen["limen<br/>compositor"]
    limen_protocols["limen-protocols<br/>the limen_* protocol XML that limen and its clients share"]
    metator["metator<br/>window manager"]
    victi_shell["victi-shell<br/>bar, dock, lock, ..."]
    victi_portal["victi-portal<br/>screenshots, screen casts"]
    xdp["xdg-desktop-portal"]
    scaena["scaena<br/>scene runtime: draws their frames, panels and dialogs"]
    victi_settings["victi-settings<br/>the Settings window"]
    victi_config["victi-config<br/>settings schema and defaults"]
    files[("~/.config/victi/*.toml")]

    victi_session -->|"starts"| limen
    victi_session -.->|"starts"| metator
    victi_session -.->|"starts"| victi_shell
    victi_session -.->|"starts"| victi_portal
    apps -->|"Wayland"| limen
    metator -->|"window management, one client only"| limen
    victi_shell -->|"layer shell, glass"| limen
    victi_portal -->|"screen capture"| limen
    victi_portal <-->|"D-Bus"| xdp
    limen --- limen_protocols
    metator -->|"drawn with"| scaena
    victi_shell -->|"drawn with"| scaena
    victi_portal -->|"drawn with"| scaena
    victi_settings -->|"drawn with"| scaena
    victi_settings -->|"writes"| files
    files -->|"read by every part through"| victi_config

    classDef here stroke:#888,stroke-width:4px
    class limen here
```

You are here: **limen** (the node with the thick border). Solid arrows point from a client to what it uses; the launcher starts every part.

## Status

Version 0.3.1 (all nine VictiDE repositories carry the same version and are released together). Linux on Wayland, x86_64. Tested by the project's own suites on software Vulkan (lavapipe) and on one desktop computer: an NVIDIA GeForce RTX 4060 with NVIDIA's proprietary driver, one monitor, an Arch-based system. **Not tested:** AMD and Intel graphics (Mesa's drivers), laptops, more than one real monitor, sleep and resume, and a real screen reader. For limen in particular: on the console (DRM) it has run one monitor at 8 and 10 bits, 60 and 240 Hz, with one switch to another console and back; see "Known limits".

## What it does

- Three backends: DRM/KMS on a console (libseat, atomic modesetting, every connected monitor, libinput), nested as a window inside another Wayland compositor, and headless for tests.
- A wgpu (Vulkan) renderer that composes in linear light, repaints only what changed, imports dmabufs without copies and supports explicit sync.
- Materials for any client: `limen_materials_v1` and `ext-background-effect-v1` draw glass under parts of a surface; a client may bring its own WGSL material shader, run under a time budget.
- One window manager, over `limen_window_management_v1`: targets, springs, decorations, focus, bindings, and effects over windows (rounded corners, shadows, blur, dim, tint, a window shader). Without a window manager, `--fallback-placement` puts windows in columns.
- Several outputs in one space, each with its own mode, fractional scale and transform; `wlr-output-management`, gamma ramps (night light) and output power management.
- The protocols programs expect: xdg-shell, layer-shell, session lock and idle, clipboard and drag and drop, input methods, screen capture (`ext-image-copy-capture-v1`, `wlr-screencopy`), `ext-workspace-v1` and `wlr-foreign-toplevel-management` for bars and taskbars of other projects. The full table is in [docs/reference.md](docs/reference.md#served-protocols).
- X11 programs through `xwayland-satellite` (`--xwayland`).
- A kiosk mode (`--kiosk -- COMMAND`) that runs one client full-screen, which the login screen uses.

## Install

limen is installed as one of VictiDE's packages, together with the others and at the same version. On Arch Linux, with the installer of the [latest release](https://github.com/VictiDE/victi-session/releases/latest), which installs every part (VictiDE is not in the AUR yet):

```
curl -fLO https://github.com/VictiDE/victi-session/releases/latest/download/install-victi.sh
bash install-victi.sh --dry-run   # checks and downloads; installs nothing
bash install-victi.sh
```

This repository becomes the package `limen`. Building from source and the build dependencies: [victi-session, "Install"](https://github.com/VictiDE/victi-session#install).

From source, the repositories build against each other by relative path, so they sit side by side:

```
git clone https://github.com/VictiDE/victi-session.git
sh victi-session/dev/setup.sh       # clones the other eight repositories next to it
cd limen && cargo build --release
```

## Use

In a VictiDE session the launcher starts limen; you rarely run it by hand. To see it alone, as a window of the Wayland desktop you are in:

```
limen --backend nested --socket limen-nested --fallback-placement
WAYLAND_DISPLAY=limen-nested foot
```

On a console, first ask what the DRM backend would do on the machine (it reads only, and never takes the screen):

```
limen --drm-probe
```

`limen --help` lists every option; `limen debug NAME state` asks a running limen started with `--debug-socket NAME` for its scene as JSON.

Settings are in `~/.config/victi/limen.toml` (keyboard, pointer and touchpad, outputs, cursor, motion, rendering), read through victi-config and applied live where that is safe. One monitor, for example:

```toml
[[output]]
name = "DP-1"
mode = "2560x1440@144"
scale = 1.0
```

## Documentation

| | |
|---|---|
| [docs/architecture.md](docs/architecture.md) | the design: role, renderer, outputs, client protocols, the launcher channel |
| [docs/reference.md](docs/reference.md) | details kept out of this page: every feature at length, the served protocols, the debug socket's requests, the test commands |
| [docs/drm.md](docs/drm.md) | running on a console: first run, VT switches, what the real runs showed, how it can fail |
| [docs/nested.md](docs/nested.md) | running as a window inside another compositor |
| [docs/capture.md](docs/capture.md) | screen capture through the standard protocols |
| [docs/color.md](docs/color.md) | what the pipeline assumes about colour, gamma ramps, and what HDR would take |
| [docs/material-shaders.md](docs/material-shaders.md) | clients' own material shaders: the interface, the limits, the watchdog |
| [docs/window-effects.md](docs/window-effects.md) | effects over other programs' windows |
| [docs/animation-shaders.md](docs/animation-shaders.md) | opening, closing and resizing windows drawn through your own WGSL |
| [docs/performance.md](docs/performance.md) | what a frame costs and how that is measured |
| [docs/memory.md](docs/memory.md) | what the process holds over a long session and how to see it |
| [docs/gpu-errors.md](docs/gpu-errors.md) | rejected work, a lost device, the card out of memory |
| [docs/limits.md](docs/limits.md) | caps on what a client can make limen hold |
| [docs/lock-security.md](docs/lock-security.md) | what limen guarantees while the session is locked |

## Tests

```
cargo test                             # software Vulkan (lavapipe)
LIMEN_TEST_GPU=hardware cargo test     # on the GPU; the dmabuf tests need it
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The tests run limen headless and compare geometry and pictures; pictures go to `target/scenarios/`. The scenarios of the whole desktop are in victi-session.

## Known limits

- On DRM, untried: several real monitors, hot-plug of a real monitor, several console switches in a row.
- Direct scan-out and the hardware cursor plane are written but off unless asked for (`LIMEN_CURSOR_PLANE=on`); variable refresh is set on the connector but the frame clock does not schedule for it.
- No HDR and no `wp_color_management_v1`.
- Window effects and the gamma ramps of the night light pass their tests on software rendering and have not been looked at on a real monitor.
- `limen_window_management_v1` changes incompatibly between revisions: limen and metator must be the same version.

## Contributing and security

Report a problem in the issue tracker of the repository it belongs to; when it is not clear which part is at fault, use [victi-session's](https://github.com/VictiDE/victi-session/issues) and attach the output of `victi-session --version --all`. Changes come as pull requests against `main`. `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` should pass.

Do not open a public issue for a vulnerability. Use GitHub's private vulnerability reporting on this repository: the Security tab, "Report a vulnerability".

## Licence

GPL-3.0-only: [LICENSE](LICENSE) is the text of the GNU General Public License, version 3. Parts of some files are adapted from other projects; [THIRD-PARTY.md](THIRD-PARTY.md) names them.

Logo: the VictiDE logo (`docs/pictures/victide-logo.svg`) is VictiDE's own artwork, Copyright (C) 2026 The VictiDE authors, under the GNU General Public License, version 3, as victi-settings (where it ships) records it.
