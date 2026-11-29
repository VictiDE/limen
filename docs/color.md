# Colour: what limen assumes, and what HDR and colour management would take

limen does not implement `wp_color_management_v1` or HDR output yet. This page says what the pipeline assumes today, what serving the protocol and driving an HDR monitor would change in each stage, in which order to build it, and what can be checked on the hardware at hand.

## The pipeline today

| Stage | Where | What it assumes |
|---|---|---|
| Client buffers | `render/import.rs`, `shaders/compose.wgsl` | every pixel is sRGB-encoded (the sRGB transfer function), BT.709 primaries, D65, premultiplied alpha, in 0..1. shm `ARGB8888`/`XRGB8888`, dmabuf 8-bit and `ABGR2101010`/`XBGR2101010` are all read as UNORM and decoded by the shader (un-premultiply, sRGB to linear, premultiply again). fp16 buffers are not offered (their meaning is the protocol's to say). |
| Composition | `passes/compose.rs`, `passes/material.rs`, `passes/backdrop.rs` | the working image is `Rgba16Float`, linear light, BT.709 primaries, premultiplied, nominally 0..1 with 1 = SDR white. Blending, glass (blur, refraction, tint, rim light) and the backdrop ladder all work there, so they are physically linear but relative: "1.0" is whatever the output shows as white. The background colour and the materials' colours are sRGB in, linear inside. |
| Output encoding | `passes/present.rs`, `shaders/present.wgsl`, `render::Transfer` | clamp to 0..1, encode with the sRGB transfer function (by the hardware for `*Srgb` targets, else in the shader), 8 or 10 bits (`XRGB8888`, `XBGR2101010`, `XRGB2101010` on DRM), dithered under glass only. `Transfer` has one variant, `Srgb`. The cursor is laid over in the same pass, in linear light. |
| KMS | `backend/drm/atomic.rs` | every modeset resets `HDR_OUTPUT_METADATA` to none, `Colorspace` to `Default`, and the CRTC's `GAMMA_LUT`, `DEGAMMA_LUT` and `CTM` to identity: the monitor gets plain SDR RGB. `max bpc` is left to the driver. |
| Captures | `capture/` | the same present pass, so captures are sRGB-encoded 8 or 10 bits, as the screen. |

What follows from it: a monitor whose native primaries are wider than sRGB (the G40B's red is at x 0.673, sRGB's at 0.64) shows sRGB content oversaturated, as every compositor without colour management does; and nothing brighter than SDR white can be asked for.

## What each stage would need

### 1. Per-surface colour descriptions (`wp_color_management_v1`)

- The protocol (`staging/color-management`): a manager global with the features and the named primaries and transfer functions limen supports, `get_surface` for a surface's image description (double-buffered, applied with the commit like the materials' state, `SurfaceMaterials` is the model), `get_output` for an output's description (what the output is set to, sent again when it changes), parametric descriptions (primaries, transfer function, luminances, mastering metadata) and, later, ICC.
- Import: the image description travels with the surface's texture (`SurfaceTexture`), and the compose shader gets, per quad, a decode (inverse transfer function: sRGB, gamma 2.2, PQ, HLG, linear for scRGB) and a 3x3 matrix from the surface's primaries to the working space's. fp16 buffers (`ABGR16161616F`) become possible for scRGB and linear content; with them values outside 0..1 are meaningful and must not be clamped before the working image.
- Damage, culling, glass: unchanged in kind (the description is part of what a surface is; a new description damages the surface).

### 2. A wider working space

- The working image stays `Rgba16Float`, linear, but its primaries become BT.2020 (or stay BT.709 with negative values allowed: scRGB; BT.2020 keeps all values non-negative for real content, which glass blur and the dither like better), and 1.0 is defined as the SDR reference white (203 cd/m² by BT.2408, or the output's configured SDR white). HDR content goes above 1.0.
- Glass works in that space as before; tint and rim light colours are converted from sRGB once. The backdrop ladder is linear and handles values above 1 already (half floats reach 65504).
- Captures: an output capture would be tone-mapped back to SDR sRGB for SDR clients (portals), or handed out in a 10-bit PQ format with a description where the client asks for one.

### 3. HDR output

- KMS: the connector's `Colorspace` = `BT2020_RGB`, `HDR_OUTPUT_METADATA` = a blob with the static metadata (type 1: EOTF ST 2084, the mastering display's primaries and luminances, MaxCLL, MaxFALL), `max bpc` ≥ 10, a 10-bit scan-out format (`XBGR2101010`/`XRGB2101010`, which the TEST_ONLY ladder already tries first). All three need a modeset on most drivers; the ladder's colour reset must then set them instead of clearing them, and the modeset sparing other outputs (`build_modeset`) stays as it is.
- Present: a second `Transfer` variant, PQ: linear BT.2020 in units of the SDR white → absolute luminance (× SDR white in cd/m²) → ST 2084 encode. The dither stays under one 10-bit step.
- Per-output SDR white level (`[[output]] sdr_white = 203`, live), and a tone-mapping step where content exceeds what the monitor can show (its EDID's desired max luminance, or a configured peak): a simple per-pixel curve (BT.2390 EETF) in the present pass first, scene-adaptive later.
- The cursor and the DRM cursor plane: the cursor image is SDR sRGB; in HDR it is converted to the SDR white level before it is laid over (the plane cannot do that conversion: the cursor plane is off in HDR mode until a plane colour pipeline exists).
- Direct scan-out only for buffers whose description equals the output's.

### 4. Settings and the shell

- `[[output]] hdr = true`, `sdr_white`, `peak` in `limen.toml`, applied live with a modeset; `wlr-output-management` has no HDR fields, so the shell's settings write the file.
- The window manager hears nothing new; the bar might show whether an output is in HDR mode (a later `limen_output_v1` event).

## In what order

1. **Linear decode per surface, BT.709 working space, sRGB out** (no visible change): the shader's decode and a per-quad matrix, with only sRGB described; tests that a surface described as sRGB is byte for byte as today.
2. **`wp_color_management_v1` for SDR**: parametric descriptions with sRGB, gamma 2.2, BT.709 and Display P3 primaries, converted into the working space and clipped to BT.709 at the output; Display P3 images then look right on sRGB outputs (tests: a P3 red surface against its expected sRGB value).
3. **BT.2020 working space and fp16 buffers**: scRGB and linear content, still SDR out (values above white clipped at the output).
4. **HDR output on one monitor**: PQ present, `HDR_OUTPUT_METADATA`, `Colorspace`, `max bpc`, SDR white, a fixed tone curve; SDR content looks the same as in SDR mode at the configured white (the first thing to check by eye).
5. **PQ and HLG surfaces** (video players, games) through the protocol, tone-mapped to the monitor's peak.
6. Captures in HDR, ICC descriptions, scene-adaptive tone mapping, plane colour pipelines (cursor and direct scan-out in HDR).

Each step keeps the damage check's rule: every frame equal to a full repaint, byte for byte; the transfer functions are per-pixel and deterministic, so nothing in the damage tracking changes.

## What the hardware at hand can show

The monitor is a Samsung Odyssey G40B on HDMI-A-1 (RTX 4060, NVIDIA 620.73.04). Its EDID (`/sys/class/drm/card0-HDMI-A-1/edid`, read with `edid-decode`, made week 50 of 2024):

- **HDR static metadata block**: EOTFs traditional gamma (SDR) and SMPTE ST 2084 (PQ); static metadata type 1; desired content max luminance 400 cd/m², max frame-average 322 cd/m², min 0. An HDR10 input of a 400-nit panel (DisplayHDR 400 class): PQ output can be checked, but highlights above about 400 cd/m² are the monitor's own tone mapping.
- **Colorimetry block**: BT2020RGB and BT2020YCC: `Colorspace = BT2020_RGB` should be accepted.
- **Primaries** in the base block: red (0.673, 0.321), green (0.306, 0.633), blue (0.145, 0.056), white (0.313, 0.329): wider than sRGB in red and green, short of DCI-P3 in green; the "oversaturated sRGB" effect above is visible on it, and step 2 can be checked against it.
- **Depth and bandwidth**: deep colour 30 and 36 bit (`DC_30bit`, `DC_36bit`); the HDMI Forum block says a maximum TMDS character rate of 570 MHz (no FRL). 1920x1080 at 239.76 Hz takes a 565.22 MHz pixel clock: 8 bits per channel only (10 bits would need 1.25 × that, 707 MHz). So the 10-bit scan-out format limen used at 240 Hz (run 3) reached the monitor as 8 bits, dithered or truncated by the driver; 10 bits on the link are possible at 120 Hz (297 MHz × 1.25 = 371 MHz) and at 60 Hz. HDR on this monitor therefore means 120 Hz or below, or 8-bit PQ at 240 Hz (banding).
- **Checkable by a person**: (1) a 10-bit gradient at 120 Hz with `max bpc = 10` against the same at 240 Hz (banding visible on the panel); (2) `Colorspace` and `HDR_OUTPUT_METADATA` accepted in a `TEST_ONLY` commit (the probe can try that without master once it knows how; today it only reads); (3) the monitor's own OSD switching to its HDR mode when the metadata blob is set; (4) SDR content at a configured SDR white of about 200 cd/m² looking like the SDR desktop; (5) a PQ test pattern (stub client in step 5) with steps at 100, 200, 400 and 1000 cd/m², the last two looking alike.
- Not checkable here: displays brighter than 400 cd/m², DisplayPort HDR, a second monitor with different capabilities (none is attached).
