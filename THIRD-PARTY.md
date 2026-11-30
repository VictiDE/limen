# Third-party code in limen

limen is distributed under GPL-3.0-only (`LICENSE`). Parts of some files are adapted from the projects below; each such file says so in a header.

## niri

- Project: niri, a scrollable-tiling Wayland compositor, <https://github.com/YaLTeR/niri> (also <https://github.com/niri-wm/niri>).
- Commit: `0e0d706c3bb7efec978ae4d16190a1c85755dbea` (2026-11-28, niri 26.4.0).
- Licence: GPL-3.0-or-later; used in limen under GPL-3.0.
- Copyright: Ivan Molodetskikh and the niri contributors.

Files of limen with code adapted from niri:

| limen file | niri file | What |
|---|---|---|
| `src/protocol/gamma.rs` | `src/protocols/gamma_control.rs` | the `wlr-gamma-control-unstable-v1` server: one control per output, `failed` for a second control or an output without ramps, the ramp reset when the control goes; rewritten for limen's dispatch, with a bounded `pread` of the table instead of a blocking read, and `invalid_gamma` for a table of the wrong size |
| `src/backend/drm/gamma.rs` | `src/backend/tty.rs` (`GammaProps`, `set_gamma_for_crtc`) | choosing `GAMMA_LUT` or legacy gamma by the CRTC's properties, the `drm_color_lut` blob layout, the identity ramp for legacy gamma; the ramp goes into limen's own atomic requests instead of a separate property set, and there is no `CTM` fallback |
