# Performance

What limen's frames cost, how that is measured, and what makes them cheap without costing quality: every frame is still byte for byte what a full repaint gives (the one stated exception is the cursor plane, below).

## The benchmark

`tests/perf` builds desktop scenes with the test window manager (shell surfaces as wallpaper, windows, a terminal, a glass bar and glass frames; real stub-client windows shown again through views for the overview) and makes one change per frame:

| Scene | Output | What changes every frame |
|---|---|---|
| `idle-1440` | 2560x1440 | nothing; the output is asked for a frame and finds nothing to do |
| `blink-1080-bar` | 1920x1080 | a cursor cell blinking in a terminal right under a glass bar (σ 22, full width), within reach of its blur |
| `blink-1440`, `blink-2160` | 2560x1440, 3840x2160 | the same without the bar |
| `blink-1440-bar`, `blink-2160-bar` | 2560x1440, 3840x2160 | the same with the bar |
| `clock-1440-bar` | 2560x1440 | a clock redrawn on the glass bar's own surface |
| `spring-1440-bar` | 2560x1440 | a window moving under the default spring (retargeted every 12 frames), the bar above |
| `video-1440` | 2560x1440 | a full-screen opaque surface with a new shm buffer every frame (three in turn) |
| `glass-frames-20` | 2560x1440 | twenty overlapping windows, each over a glass frame (σ 16, rounded, tinted, rim); the top one and its frame move under the spring |
| `overview-12` | 2560x1440 | twelve windows under a dimming layer, twelve views of them at half size with rounded clips moving under the spring |
| `two-outputs` | 2560x1440 + 1920x1080 | the blinking cursor on the first output, a glass bar on each |

Per frame it records the GPU time (timestamps written before and after the frame's commands, `render::profile::GpuTimer`), the CPU time of `Limen::output_due` (building, encoding and submitting the frame, frame callbacks), render passes and copies, draw calls, pixels drawn (each draw's area inside its target and scissor; copies count their texels) and shm bytes uploaded. It reports medians over the frames (counters as means).

Run it on the GPU, in release mode:

```sh
LIMEN_TEST_GPU=hardware cargo test --release --test perf -- --ignored --nocapture bench
```

- `LIMEN_BENCH_FRAMES` (300) frames per scene after 30 to warm up; `LIMEN_BENCH_ONLY=blink-1440,video-1440` some scenes; `LIMEN_BENCH_FULL=1` resets the damage tracker before every frame (a full repaint each time, for comparison); `LIMEN_BENCH_LABEL` names the results file `target/perf/bench-LABEL.json`.
- `LIMEN_BENCH_HZ` (1000): the outputs' refresh rate. Frames follow each other as fast as the outputs take them. At 60 Hz the RTX 4060 drops to a low clock between frames (700 to 2460 MHz were seen within one run, and the same scene's median varied tenfold between runs); at 1000 Hz the GPU stays busy enough that runs agree within a few per cent.
- The host is someone's desktop with a live session on the same GPU: compare before and after in the same session, alternating. The table below comes from three rounds of "build at the commit before the work, run; build now, run", and gives the median of the three runs' medians. To redo it, build the benchmark at `04f2473` (the instrumentation and the benchmark, nothing else; copy the current `tests/perf/bench.rs` and `scenes.rs` over it, without `damage.rs`) into one checkout and the current tree into another, and run the two binaries in turn.

## Before and after

RTX 4060 (NVIDIA 620.73.04), release build, `LIMEN_BENCH_HZ=1000`, 300 frames per scene, three alternating rounds, median of the runs' medians. Before: `04f2473` (whole-frame repaints, as on `main`). After: this branch. GPU and CPU are milliseconds per frame; counters per frame (before → after).

| Scene | GPU ms before | GPU ms after | CPU ms before | CPU ms after | Passes | Draws | Mpx drawn | Upload MB |
|---|---|---|---|---|---|---|---|---|
| idle-1440 | 0 | 0 | 0.009 | 0.011 | 0 → 0 | 0 → 0 | 0 → 0 | 0 → 0 |
| blink-1080-bar | 0.215 | 0.046 | 0.733 | 0.304 | 15 → 15 | 18 → 16 | 9.34 → 0.08 | 2.80 → 0.00 |
| blink-1440 | 0.229 | 0.005 | 0.957 | 0.163 | 2 → 2 | 6 → 2 | 14.37 → 0.00 | 4.98 → 0.00 |
| blink-1440-bar | 0.357 | 0.047 | 1.303 | 0.279 | 15 → 15 | 18 → 16 | 16.05 → 0.09 | 4.98 → 0.00 |
| blink-2160 | 0.559 | 0.007 | 2.652 | 0.172 | 2 → 2 | 6 → 2 | 32.33 → 0.00 | 11.20 → 0.00 |
| blink-2160-bar | 0.821 | 0.069 | 3.102 | 0.329 | 15 → 15 | 18 → 16 | 34.85 → 0.10 | 11.20 → 0.00 |
| clock-1440-bar | 0.365 | 0.019 | 0.516 | 0.222 | 15 → 4 | 18 → 4 | 16.05 → 0.01 | 0.47 → 0.01 |
| spring-1440-bar | 0.321 | 0.048 | 0.346 | 0.148 | 15 → 2 | 16 → 8 | 14.36 → 1.78 | 0 → 0 |
| video-1440 | 0.173 | 0.170 | 3.189 | 2.537 | 2 → 2 | 2 → 2 | 11.06 → 7.37 | 14.75 → 14.75 |
| glass-frames-20 | 1.509 | 1.324 | 1.211 | 1.675 | 78 → 78 | 94 → 233 | 41.94 → 30.27 | 0 → 0 |
| overview-12 | 0.591 | 0.266 | 0.209 | 0.288 | 2 → 2 | 27 → 51 | 28.53 → 5.34 | 0 → 0 |
| two-outputs | 0.357 | 0.187 | 1.536 | 0.603 | 28 → 28 | 29 → 28 | 15.41 → 3.74 | 4.98 → 0.00 |

CPU is the CPU time of the test thread for the step (the compositor's loop with `output_due`, the window manager, the change; `thread_ms` in the results), which a busy host does not inflate; the wall time of `output_due` alone (`cpu_ms`) was close to it in this run but swung by a factor of two between runs while the host's load average was 17 to 35. GPU medians of the three runs agreed within 10 % for most scenes (the per-run medians are in the results files). Passes still count the ladder's passes when a kept capture is brought up to date (each over a few hundred pixels around the change).

What the numbers say:

- A blinking cursor no longer costs a frame: 0.23 ms of GPU at 2560x1440 (0.5 ms at 3840x2160) becomes a few microseconds (two passes over a cell), and the CPU no longer copies and uploads the whole terminal buffer (5 to 11 MB a frame) but the cell.
- Near a glass bar, the bar's capture is not taken again: the ladder is brought up to date around the cell and the glass redrawn where it reads it.
- A clock on the bar's own surface draws from the kept capture: no capture at all.
- A window moving under a spring repaints where it was and is; the bar does not take a capture unless the window comes within reach of its blur.
- A full-screen video is not much cheaper on the GPU (everything changes), but nothing under it is drawn (no clear, no wallpaper), it is written without blending, and its rows go to the GPU through one kept buffer instead of a new one per frame.
- Twenty glass frames with the top window moving: captures are taken again only for the regions that read what moved; the GPU work is still large because the windows overlap and the moving one is under or over most frames' reach, and planning the repaint of forty regions and quads costs about half a millisecond more CPU than the full repaint did (see Remaining). The overview pays a little planning too (fifty draws, one per quad and rectangle) for less than half the GPU time.
- Two outputs: the one that did not change renders nothing (as before); the changing one repaints the cell.
- Idle: nothing is rendered when nothing changed, as before (0 frames in a second left alone).

## Glass with many captures

`glass-frames-20` was the most expensive scene (hot spot 1 below). Looking at one of its frames (`LIMEN_DEBUG_GLASS`, a temporary print of the plan): every frame repaints the whole output (3.63 of 3.69 Mpx). The top window moves; the frames below share captures (frames 4 to 19 share the fourth, past `MAX_CAPTURES`), and a capture's copy area must be repainted, so the repaint spreads from frame to overlapping frame until it covers all of them. Of the 30 Mpx shaded per frame, about 10 went to captures (copies and ladders), 7 to glass, 9 to composing and 3.7 to the present pass. The glass shaded 0.33 Mpx per frame for twenty frames, although each frame's glass is under an opaque window but for a ring 12 pixels wide: it was not culled, for two reasons:

- the cover of opaque surfaces was kept as disjoint rectangles, bounded to 64; twenty overlapping windows split it into more than that, and from then on lower windows' covers were dropped (less cover only draws more, so the bound is safe, but here it hid almost nothing);
- what a quad or region draws is the bounding box of its visible pieces per repainted rectangle: for a ring, the whole frame.

Changed (`material::plan_repaint`): the cover keeps the opaque rectangles themselves, overlapping (`Region::add_overlapping`; it is only subtracted from), so it holds one rectangle per window; and where the visible pieces are less than half their bounding box (up to eight pieces) they are drawn as pieces, a scissored draw each. Every frame stays equal to the full repaint (`LIMEN_VERIFY_DAMAGE`: `tests/perf/damage.rs` and the whole suite).

RTX 4060, release, `LIMEN_BENCH_HZ=1000`, 300 frames, three alternating rounds against the tree before the change, on a host with a load average of about 22 and other GPU users:

| Scene | GPU ms before | GPU ms after | GPU p90 before → after | CPU ms before → after | Draws | Mpx shaded |
|---|---|---|---|---|---|---|
| glass-frames-20 | 1.238 (1.238, 1.283, 1.235) | 1.000 (1.011, 0.999, 1.000) | 1.61 → 1.06 | 0.62–0.81 → 0.59–0.86 | 233 → 326 | 30.27 → 23.14 |
| overview-12 | 0.260 | 0.259 | 0.27 → 0.27 | 0.14–0.18 → 0.13–0.18 | 50.5 → 63.6 | 5.34 → 5.31 |

Tried and not kept: copying and blurring, for a capture shared by several regions, only their sample areas grown by the margin instead of their bounding box (exact, by the same margin argument): 30.27 → 29.63 Mpx, GPU within the noise (1.27 → 1.21 ms median), more passes and CPU (78 → 88 passes, 233 → 310 draws); the bounding box was not where the cost was. Not tried: a half-resolution start of the ladder's memory (it saves memory, not time: the full-resolution steps are already skipped when no σ needs them), and the spreading itself, which needs either a pyramid per capture (memory) or the backdrop of a capture composed into its base without touching the working image, so that a capture's copy area need not be repainted (see Remaining).

### After the correctness fixes (2026-11-29)

Every frame now runs in GPU error scopes (`docs/gpu-errors.md`), every scissor goes through a clipping choke point, and the frame keeps a little more state (the previous frame's description, carried damage). Same method as above (RTX 4060, release, 1000 Hz, 300 frames, three alternating rounds, median of the runs' medians), before: `main` at `3d84abd`, after: branch of work at `7df381f`:

| Scene | GPU ms before | GPU ms after | CPU ms before | CPU ms after | Passes | Draws | Mpx drawn | Upload MB |
|---|---|---|---|---|---|---|---|---|
| blink-1440-bar | 0.047 | 0.046 | 0.348 | 0.337 | 15 → 15 | 16.0 → 16.0 | 0.09 → 0.09 | 0.00 → 0.00 |
| glass-frames-20 | 1.314 | 1.324 | 1.915 | 1.921 | 78 → 78 | 232.6 → 232.6 | 30.27 → 30.27 | 0.00 → 0.00 |
| video-1440 | 0.155 | 0.155 | 3.080 | 2.736 | 2 → 2 | 2.0 → 2.0 | 7.37 → 7.37 | 14.75 → 14.75 |

The work is the same to the draw; the times are within the spread of the runs (GPU per run: glass-frames-20 1.24 to 1.34 before, 1.30 to 1.52 after; CPU per run: blink 0.26 to 0.36 both). A first set of rounds taken while other test suites ran on the host had glass-frames-20 at up to 3.3 ms in both builds' later rounds: the GPU clocks down when the CPU is starved.

## What makes it cheap

All of this is in `docs/architecture.md` (Damage and occlusion; Materials): per-surface damage from clients' buffer damage and from what moved; scissored compose, glass and present passes; buffer age for the output images; glass spreading damage exactly as far as the ladder reads; a kept capture drawn from or updated in place; occlusion culling; opaque quads written without blending; partial shm uploads; damage reported to capture clients and to the nested host; DRM frames drawn late (`docs/drm.md`); direct scan-out behind a flag; the cursor plane (below).

Powered-off outputs (`[lock] monitors_off_after`, `wlr-output-power-management`; `docs/drm.md`, Power) draw nothing and commit nothing; their surfaces' frame callbacks come from the once-a-second sweep, so clients that draw on callbacks idle too. With variable refresh, content slower than the monitor is shown at its own pace (drawn at once past a refresh interval) and nothing is drawn faster than the mode's rate (`docs/drm.md`, Variable refresh).

## Groups (materials version 4)

`bench_glass_frame` (`tests/materials/bench.rs`) has three drop scenes at 1920x1080 over the showcase wallpaper, every frame repainted in full: an island (400x36), a neck (320x14) and a sheet (520x420) as three regions on their own; the same as one group of three; and a group of eight (five strips across the sheet melting in). Each region or group: σ 12, refraction 6 over 14, rim light, tint. On lavapipe (llvmpipe, 256-bit), debug build, `LIMEN_BENCH_FRAMES=40`, 2026-12-01, on a host with a load average of about 40 from other builds (so the absolute figures are inflated and noisy; only the comparison within one run means anything):

| Scene | ms/frame | over no glass | CPU encoding |
|---|---|---|---|
| no glass | 30.2 | | 1.5 |
| one bar (σ 22) | 141.9 | +111.7 | 6.5 |
| drop, three regions | 108.7 | +78.5 | 5.3 |
| drop, one group of 3 | 97.5 | +67.3 | 5.2 |
| drop, one group of 8 | 91.0 | +60.7 | 4.8 |

A group is one instance over the members' bounding box instead of one per region, and the three regions overlap (the neck's top and bottom are drawn twice), so the group of three is no dearer than the regions; within the noise of this host, eight members cost no more than three. What a member adds per pixel of the box is two rounded-rectangle distances and two smooth minima (a few dozen ALU operations), against the eight to thirty bilinear fetches every glass pixel makes for the blur, the bend and the frost; on a software renderer it does not show next to them. Where the box is much larger than the union (members far apart), the pixels outside still pay the distances before they are discarded. Not measured on a GPU.

## Exact and approximate

- **Exact, byte for byte** against a full repaint: everything above. `LIMEN_VERIFY_DAMAGE=1` renders every frame of every test a second time in full (no damage, nothing hidden skipped, no capture kept or updated) into images of its own and compares the working image (`Rgba16Float`) and the output image byte for byte; a difference panics with where it is. Every test target passes in that mode on lavapipe and on the RTX 4060, and `tests/perf/damage.rs` runs the benchmark's scenes, small, in that mode in the normal suite. A deliberately broken damage rule was caught by it (one test failed with the differing pixels).
- **Against `main`'s full repaint**: identical, with one stated difference: the background is now written as the nearest half float (ties to even) of its value, by the clear and by the fill alike, where `main` handed the driver the unrounded value for a clear. Both round to nearest; an 8-bit output can differ only if the driver rounded a clear differently.
- **Approximate**: the cursor plane (`LIMEN_CURSOR_PLANE=on`; off by default on DRM until it has run on a display; `docs/drm.md`) blends the cursor in the display engine, on sRGB-encoded premultiplied values, where the composed cursor blends in linear light: pixels where the cursor is opaque or clear are the same (within 1), its antialiased edge differs, by up to 48 levels for a half-covered pixel of the arrow's dark outline over a light background (measured on lavapipe, `clients` `cursor_plane::the_cursor_is_on_the_plane_and_looks_as_composed`). Direct scan-out shows the client's bytes as they are; composing them decodes to linear half floats and encodes again, which gives back the same 8-bit values (the half floats' error is under a twentieth of an 8-bit level after encoding), so the two show the same picture.

## The pointer over a still desktop

With the cursor on a cursor plane a pointer move is no frame: the plane's position is committed alone, nothing is rendered and no frame callback is sent (`docs/drm.md`, The cursor plane). `tests/perf/cursor_plane.rs`, 200 pointer steps over the idle 1280x720 desktop with the bar, on the headless backend's made-up plane (lavapipe):

| | frames due | rendered | pixels drawn | frame callbacks | plane commits |
|---|---|---|---|---|---|
| cursor plane | 0 | 0 | 0 | 0 | 200 |
| composed | 200 | 200 | 132 786 (about 660 a step: where the cursor was and is) | one per visible surface per frame | 0 |

On DRM each composed step is also a page flip of the primary plane and up to one frame per refresh of every visible window's frame callbacks (at 240 Hz, 240 a second per window while the mouse moves).

## The pointer at a mouse's report rate

A gaming mouse reports up to 8000 times a second, and libinput hands limen each report as an event; an 8000 Hz mouse wakes limen's loop that often whatever limen does. What limen does with each one is kept small, and what it tells clients is paced by frames, not by reports (`input::pointer`):

- **Each motion event** moves the pointer, the drawn cursor and a pointer operation at once (the cursor of the next frame, a window under an interactive move, is never late), sums the relative motion and counts the activity for idle notifications. No hit test, no event to a client, no log line.
- **After the dispatch**, one frame is asked for the cursor (if it is drawn into frames or a client shader reads the pointer), however many motions the dispatch brought. A frame asked for the cursor does not make the surfaces under the pointer due to be picked again (it changes nothing under it).
- **Clients hear of the motion** at most once per frame period of the output under the pointer: at the end of the dispatch if a period has passed since they were last told, else when it ends (one timer, `pointer-motion` in `wakes`). Then: one hit test, one `wl_pointer.motion` with the latest position and one `frame`; `zwp_relative_pointer_v1.relative_motion` with everything summed since the last time (never dropped; the protocol's numbers are 24.8 fixed point, so each sum goes rounded to 1/256 and the rest goes with the next, and over any number of motions a client's sum stays within 1/512 of the device's); the window manager's pointer window (focus follows the mouse) and `limen_pointer_position_v1` positions from the same moment (the latter were already paced to the fastest output). Latency: at most one frame period, and none for the first motion after a pause.
- **Order is kept**: any other event from the seat (a button, an axis, a key, a gesture, a touch, a pointer operation starting) first sends the motion waiting, so a button arrives after the motion that led to it, at the position it was pressed at.
- **A dispatch that brought pointer motion and nothing else** (no other source woke the loop, no other input; the motion not due to be told; no pointer operation, drag, popup grab, capture, lock, or hot corner crossed) does only what motion needs: the cursor's frame or plane, the pointer's watches, the clients' sockets flushed. The rest of `after_dispatch` runs in the next dispatch that brings anything else, at the latest when the motion is told (`wakes` counts `motion-only-dispatches`).
- **Idle notifications** hear of motion at most every 50 ms (smithay takes their timers out of the loop and puts them back on every notification); a key or a button tells them at once.

Measured on the headless backend with the test feed (`test-feed-motion RATE SECONDS RADIUS [BATCH]` on the debug socket with `LIMEN_TEST_HOOKS=1`: a thread of its own queues relative motions along a circle at the rate asked for, which the loop takes as it takes libinput's, all that is queued in one dispatch) and frames that draw nothing (`test-render stub`, so that lavapipe's drawing does not hide what handling the pointer costs), two outputs (60 and 100 Hz), the cursor drawn into frames, release build, victi-shell's `run.py --pointer-load 4 --render-stub` (and `--with-vitreus`). At 8000 motions a second over a window and over the Vitreus look's wallpaper (the 60 Hz output; the client is told 57 times a second, with three hit tests each):

| | limen's thread, CPU | hit tests a second | events to the client a second | the client's wake-ups a second |
|---|---|---|---|---|
| over a window, before | 31 % | 30 010 | 22 739 | (a test client) |
| over a window, after | 7.8 % | 172 | 171 | (a test client) |
| over the Vitreus wallpaper, before | 29 % | 30 067 | 22 841 | 30 647 (14.7 % CPU) |
| over the Vitreus wallpaper, after | 7.6 % | 171 | 266 | 754 (1.4 % CPU) |

At rest, before and after: no frame, about one turn of the loop a second. `tests/clients/pointer_rate.rs` holds it: 8000 motions a second for a second reach the client as at most one motion a frame period, with at most three hit tests each, no more frames than the refresh rate, relative motion summed within 1/256 of what was fed, and nothing sent, drawn or armed once the mouse is still; a button comes after the motions before it, at their last position.

### A client shader that reads the pointer

A material shader with the pointer flag (a glass whose rim is lit from where the pointer is) is drawn again whenever the pointer it sees moves, with its capture of what is behind and the blur ladder under it; a look's glass the size of the screen made that a whole frame of shading, capture and blur on every frame the pointer moved (about 33 Mpx a frame on two 1080p outputs), on every refresh of a 240 Hz monitor. Client shaders see the pointer move at most `materials::POINTER_RATE` (60) times a second: between two of its steps they keep the last position they were given, a move within the step arms one timer for its end (`material-pointer` in `wakes`), and the last position is always shown. The cursor itself and the clients' pointer events keep the output's pace. What a still pointer costs is unchanged: nothing.

An animated client shader (one that reads the time without a pace of its own) kept frames coming at the output's rate while nothing else moved: 240 whole-glass repaints a second on a 240 Hz monitor. It is now drawn at the output's rate divided by the smallest whole number that brings it to at most `materials::SHADER_RATE` (75), in step with the refresh (240 Hz: every fourth, 60 a second; 144 Hz: every other one; 60 and 75 Hz: every one, as before). Windows moving, the cursor and anything else that asks for a frame keep the output's pace.

### Rates

`limen debug NAME rates [SECONDS]` reads `wakes` twice, SECONDS (1) apart, and prints each output's refresh rate and the frames it showed a second, then each client's commits, frame callbacks asked and pointer events a second (a scene's process named by its `.plm`). It changes nothing: it is safe on a session in use.

## The screen's colours

Averaging frames into 8 × 8 cells for a watching client (`limen_screen_colour_manager_v1`, [capture.md](capture.md)) costs nothing while nobody watches: no pass is made, no timer runs, nothing is read back, and a full-screen window is scanned out directly as before. While someone watches it adds, to at most one frame of each output in 100 ms, one render pass into a 64 × 64 target that reads the working image once, a 64 KiB copy mapped without waiting, and the sums of 4,096 blocks on the CPU; a screen at rest has no frames and so no samples (`an_idle_screen_is_not_sampled_again`).

Measured on lavapipe (the software Vulkan driver the tests use, two rasterizer threads, three cores) at 1920 × 1080, a window redrawn as fast as it can be for three seconds (`tests/clients/screen_colour.rs`, `colour_cost_at_1920x1080`, run by hand with `--ignored --nocapture`):

| | |
|---|---|
| recording and submitting the pass (limen's thread) | 2.6 ms |
| reading the blocks back and summing them | 0.27 ms |
| from the frame to the numbers | 12 ms |
| a frame without a watch / with one | 83.8 ms / 88.4 ms (lavapipe draws a 1080p frame in about 84 ms; about every other frame was sampled) |

On lavapipe the pass itself runs on the CPU, about 10 ms a sample, so a screen that changes all the time costs up to a tenth of a core more while watched. On a graphics card, measured by victi-shell's `tests/e2e/run.py --plugins` (`plugins_colour`, a 1280 × 720 output, a window redrawn every frame, the same run on lavapipe beside it):

| | NVIDIA RTX 4060 | lavapipe |
|---|---|---|
| recording and submitting the pass (limen's thread) | 0.25 ms | 0.19 ms |
| reading the blocks back and summing them | 0.02 ms | 0.02 ms |
| from the frame to the numbers | 1.2 ms | 2.1 ms |
| frames a second, nobody watching / watched | 59.4 / 59.1 | 59.4 / 59.9 |

Both drew every frame of the 60 Hz output with or without a watch. The pass's own time on the card was not measured (limen takes no GPU timestamps); it reads the frame once (16 MiB at 1920 × 1080 in `Rgba16Float`), which a card that reads hundreds of gigabytes a second does in well under a tenth of a millisecond, ten times a second at most. The cost to the session is then that of the frames themselves, which sampling never adds to.

## Memory

Per output: the working image, `Rgba16Float` (8 bytes a pixel: 29.5 MB at 2560x1440, 66 MB at 3840x2160), the output's images (three on DRM), and with glass the ladder: base, scratch and two mip chains, padded to multiples of 64 pixels. Without its full-resolution levels (any blur from 2.83 px: the usual case) the chains start at half resolution and the scratch image is half as wide, about 2.2 times the working image (36 MB at 1920x1080); with them (a blur under 2.83 px read in the last 600 frames and 10 s) about 4.7 times (78 MB). An output that has drawn no glass for 120 frames, or is powered off, keeps no ladder; a dark one no working image either. The damage check's reference images exist only in that mode. Window captures have their own working image (and ladder if the window has glass). The debug socket's `gpu-memory table` lists all of it, item by item ([memory.md](memory.md), "GPU memory").

### Long sessions on lavapipe (found in a soak run)

A soak run saw limen grow from 158 to 1247 MB in a 60-minute walk on lavapipe, and by about 0.76 MB per window-manager restart in a 93-restart loop; it could not tell limen's objects from the driver's. The debug state now says what is limen's: `gpu.objects` (wgpu's counters: buffers, bind groups, views, pipelines, the bytes of textures and buffers; the allocator's `allocated_bytes`, `reserved_bytes` and `blocks`). What was measured (release builds, lavapipe, 2026-11-30):

- **300 restarts of the real metator** (with victi-shell's frames) against a headless limen with two outputs (1920x1080, 1280x720 at 1.25) and three stub windows, one with glass, sampled every 10 restarts after the scene settled: everything of limen's flat from the first sample to the last (texture bytes 145.7 MB, buffer bytes 4.8 MB, allocated 150.5 MB of 201.3 MB reserved in 2 blocks, 44 bind groups, 16 buffers, 48 views, 43 fds), and so was the process (PSS with swap 251 → 241 MB, `memfd:allocation` 47 → 46 mappings and 165.5 → 165.6 MB, anonymous mappings 157 → 157 and 22.0 MB, heap 16.7 → 17.5 MB, so about 3 KB a restart). The soak's +0.76 MB a restart did not come back here; nothing of limen's grows per restart.
- **`memfd:allocation` is limen's own allocator.** lavapipe backs every `vkAllocateMemory` with a memfd of that name; wgpu's allocator (gpu-allocator) takes its memory in blocks and places limen's textures and buffers in them. The soak's steps of exactly 128 MB, up and down (47 → 191 → 320 → 448 → 704 MB in the first walk, 576 → 448 → 320 in the second), are blocks taken and given back as the high-water mark of limen's images moved: windows, outputs at mixed scales, glass ladders per output. That is limen's memory, bounded by what it shows at once; on a card it is GPU memory the same way. `gpu.objects` tells the bytes in use from the blocks reserved.
- **The anonymous mappings growing by thousands are lavapipe's shader compiler.** Changing a headless output's mode and scale 40 times, each time to one not seen before, added 302 anonymous mappings (157 → 459); the same six modes and scales repeated added none (228 → 228 after the first sixty changes), nor did 60 screenshots or 30 power cycles; 30 outputs plugged in and out added 16. Under `strace -f -k -e trace=mmap`, 460 of the 526 anonymous `mmap`s of the new-mode run were 4 KB pages of LLVM's MCJIT (`llvm::MCJIT::finalizeObject` from `libvulkan_lvp.so`): llvmpipe compiling shader variants at draw time for state it had not seen; the others were thread stacks and malloc arenas. limen's pipelines are made once per format (`present` keeps one per output format and encoding), so on a card no such growth comes from them; what a real driver does on new sizes was not measured here. The soak's walks plug outputs in and out and give them other modes and scales, with windows, glass and captures in every combination, which fits their steady 0.55 mappings a second (a guess from these two experiments, not traced in a walk); the restart loop changes none of it, hence its flat count.
- **Not explained**: the walks' heap (16 → 98 MB) and limen's +27 MB per lock step; neither was looked at here, and neither the restart loop nor the output loop above grows the heap.

The loops were scripts run by hand, not kept in the repository; the debug state's `gpu.objects` is what the soak can sample from now on.

## Remaining

Ranked by what they cost in the scenes above:

1. **Many overlapping glass regions changing together** (`glass-frames-20`: 1.0 ms of GPU at 2560x1440 since then, 1.24 before). The repaint spreads through captures over every overlapping frame (see "Glass with many captures"), so the whole output is repainted each frame; each capture taken again is a copy and ladder over its dirty regions' areas, and with several captures a frame the pyramid cannot be kept between frames (one set of textures per output). A pyramid per capture (memory: one more ladder each), updates in place per capture, or composing a capture's backdrop straight into its base (so that its copy area need not be repainted, which is what spreads) would make these as cheap as the lone bar.
2. **Full-screen client buffers** (`video-1440`): one composed pass and the present pass of the whole output; with shm, a copy and an upload of 14.7 MB a frame on the CPU (2 to 3 ms). dmabufs cost no copy; direct scan-out (`--drm-direct-scanout`) skips composition altogether once proven on a display.
3. ~~The ladder's memory~~: done (`vram`): the chains start at level 1 unless a blur under 2.83 px reads level 0, which halves the ladder ([memory.md](memory.md), "GPU memory"). Sizing to the largest σ alone saves little (the coarse levels are small).
4. **Per-frame CPU work of the plan**: with many quads and glass regions (`glass-frames-20`, `overview-12`) the repaint plan (the glass fixpoint, the top-down cover with rectangle subtraction per quad and rectangle) costs up to half a millisecond more than the full repaint's simple loop. The description, a few hash maps and vectors are still allocated every frame; the plan's lists are kept between frames.
5. ~~Frame callbacks of hidden windows~~: done (`scene::occlusion`): a window that opaque surfaces cover everywhere gets frame callbacks about once a second, as a hidden one does; captures and views still get it frames.

What would need a protocol or client change:

- Vulkan's Wayland WSI damages the whole surface on present (the nested backend tells the host the real damage only with shm); wgpu would have to offer `VK_KHR_incremental_present`.
- `wl_shm` clients that redraw a whole buffer while changing a little (no `damage_buffer`) are uploaded in full; nothing limen can do.
- Direct scan-out needs a client that allocates scan-out capable buffers: a per-surface dmabuf feedback with a scan-out tranche for a full-screen surface (`zwp_linux_dmabuf_feedback_v1`, `DmabufHandler::new_surface_feedback`) would let it.
