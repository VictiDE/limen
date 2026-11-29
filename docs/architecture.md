# limen architecture

## Role

`limen` owns the screen, the input devices and every client connection. It decides nothing about window policy and draws no interface. Three things are its job:

- show client surfaces, composed into frames;
- move surfaces to the targets the window manager sets;
- draw materials (glass, blur, refraction) under surfaces that ask for them.

## What it is built on

| Need | Source |
|---|---|
| Wayland protocol plumbing, seats, data devices, dmabuf and syncobj protocols | smithay (`wayland_frontend`, `desktop`, `backend_drm` for the DRM device types and `linux-drm-syncobj-v1`) |
| DRM/KMS, GBM, udev, libseat, libinput | smithay backends |
| Rendering | own code on wgpu (Vulkan); smithay's renderers are not used |
| Vulkan calls wgpu does not make (dmabuf import, ownership barriers) | ash, the version wgpu-hal uses, through wgpu-hal's escape hatches |
| Event loop | calloop |
| `limen_*` protocol bindings | `limen-protocols` (server side) |
| Screen capture protocols | `wayland-protocols` (`ext-image-copy-capture-v1`, `ext-image-capture-source-v1`), `wayland-protocols-wlr` (screencopy), smithay's `ext-foreign-toplevel-list-v1` |
| Settings | `victi-config` |

## Layout

Files marked `·` exist; the others are planned.

```
limen/
  Cargo.toml           one package: the limen library and binary, and the stub-client binary
  src/
  · main.rs            arguments, backend choice (without --backend: nested inside a Wayland session, else drm)
  · lib.rs             start-up order and the run loop; a library so tests run limen in-process
  · debug.rs           the debug socket (--debug-socket): scene as JSON, screenshots, input
  · guard.rs           clients dispatched one at a time; a panic in one's requests disconnects only it
  · state.rs           the one state struct the event loop owns; the window-policy hook
  · gpu_loss.rs        a lost GPU device: frames without drawing, a new device and all on it (docs/gpu-errors.md)
  · capture/           screen capture: ext-image-copy-capture, capture sources, the toplevel list, wlr-screencopy (docs/capture.md)
  · config.rs          reads limen.toml (victi-config), applies changes live
  · cursor.rs          the pointer's picture: client surfaces, shapes, xcursor themes
  · xwayland.rs        starts xwayland-satellite for X11 programs
    backend/
  · mod.rs             the backend enum: outputs, frame scheduling and frame targets per output
  ·   drm/             real session: libseat, KMS (atomic), scan-out images, page flips, libinput (docs/drm.md);
                       pump.rs: retries, fences, render time, what is on screen, tested on a fake display
  ·   nested/          a window inside another Wayland compositor: host connection, WSI or shm presentation,
                       frame callbacks as the clock, size and scale, host input and the grab (docs/nested.md)
  · headless.rs        outputs that paint into offscreen textures (tests; --outputs); a simulated swapchain
                       with real buffer ages (LIMEN_TEST_SWAPCHAIN)
    render/
  · device.rs          wgpu instance, adapter, device (opened through wgpu-hal); noticing a lost device
  · errors.rs          wgpu errors caught in scopes, counted; fatal in tests (docs/gpu-errors.md)
  · import.rs          client buffers into textures (shm, dmabuf); releasing them after the GPU
  · dmabuf.rs          what the device can import; dmabuf import; ownership barriers
  · damage.rs          what changed since the last frame: regions of pixels, per surface
  · profile.rs         what frames cost: counters, GPU timestamps for benchmarks
  · verify.rs          the damage check: every frame also rendered in full and compared
  · frame.rs           builds and submits one frame for one output
  · color.rs           transfer functions; linear blending
  · capture.rs         reading frames back (screenshots); screen capture itself is in capture/
      passes/
  ·     compose.rs     surfaces into the linear working image
  ·     backdrop.rs    the blurred copy of what is behind (a Gaussian ladder), per capture
  ·     material.rs    glass by region (refraction, blur, frost, tint, rim); the frame plan
  ·     present.rs     working image to the output's format
  · shaders/           WGSL
    scene/
  · node.rs            windows, shell surfaces, layer surfaces; a node's animated properties
  · tree.rs            stacking order, what one frame draws where, hit testing
  · transaction.rs     window-manager changes that apply together with one frame
  · placement.rs       fallback column placement (--fallback-placement)
  · outputs.rs         the outputs of the layout: primary, areas, which output shows what, the pointer's bounds
  · lock.rs            the session lock in the scene: only lock surfaces while locked
  · capture.rs         a window's surfaces drawn alone, for window capture
    motion/
  · spring.rs          damped springs of unit mass, solved exactly, with velocity
  · timed.rs           duration along a CSS cubic Bézier
  · target.rs          a value, its target and the motion under way; direct mode
    protocol/
  · compositor.rs      wl_compositor, wl_subcompositor, wl_shm, wl_buffer
  · dmabuf.rs          zwp_linux_dmabuf_v1, wp_linux_drm_syncobj_manager_v1, commit blockers
  · xdg.rs             xdg-shell, xdg-decoration (mode chosen by the WM)
  · output.rs          wl_output, xdg-output, wp_presentation
  · output_management.rs  wlr-output-management (wlr-randr, kanshi, wdisplays)
  · layer.rs           wlr-layer-shell
  · activation.rs      xdg-activation-v1, reported to the WM
  · clients.rs         the client protocols below, held in one field; their per-frame work
  · surface.rs         viewporter, fractional scale, single-pixel buffers, alpha modifier,
                       content type, tearing control; output enter and preferred scales
  · cursor.rs          wp_cursor_shape_v1
  · popup.rs           popup placement (constraints), grabs, popups of layer surfaces
  · selection.rs       data device (clipboard, drag and drop), primary selection, data control
  · pointer_ext.rs     pointer constraints, relative pointer, gestures, wl_touch
  · keyboard_ext.rs    text input, input method, virtual keyboard, shortcut inhibitors
  · shell_ext.rs       xdg dialog, toplevel icon, system bell
  · foreign.rs         xdg-foreign: parents across clients (served by limen, not smithay)
  · security.rs        wp_security_context_v1; the predicate for privileged globals
  · wm.rs, wm/         limen_window_management_v1
  · materials.rs       limen_materials_v1 and ext-background-effect-v1
  · lock.rs            ext-session-lock-v1: who may lock and unlock, `locked`, input taken away
  · limits.rs          per-client limits on what a client can make limen hold (docs/limits.md)
  · idle.rs            ext-idle-notify-v1, zwp_idle_inhibit_manager_v1
    input/
  · mod.rs             events from the backend, keyboard focus, the input hold
  · seat.rs            wl_seat with keyboard and pointer
  · keyboard.rs        key bindings (xkbcommon) before delivery
  · pointer.rs         pointer focus, pointer bindings, pointer operations
      gesture.rs  tablet.rs  ime.rs
    output/
  · mod.rs             an output's area (mode / scale, rotated by its transform), transforms
  · layout.rs          where outputs go: configured positions, the rest left to right (pure)
  · spec.rs            headless output specs (--outputs, --output, the debug socket)
  · management.rs      what each output is set to (wlr-output-management, command line, limen.toml)
                       and applying it: outputs joining and leaving the layout
      color.rs
  tests/
  · scenarios/         scripted runs against the headless backend (one test target)
  · clients/           the client protocols, driven by clients inside the test
  · nested/            limen inside limen: the nested backend against a headless host in the test process
  · materials/         the materials protocol and the glass: protocol, pictures, glass with a window manager, glass on dmabufs, showcase, bench
  · dmabuf/            dmabuf import: the global, formats, failures, lifetimes, explicit sync, scaena
  · lock/              the session lock and idle notification, with a lock client inside the test
  · capture/           screen capture: outputs and windows into shm and dmabufs, damage, cursors, grim
  · robust/            misbehaving clients: a fuzzer speaking the wire protocol, regressions, limits
  · support/           an in-test window manager on limen-protocols (client side)
  · references/        reference pictures
  tools/
  · stub-client/       a minimal client that shows coloured windows (a binary of this package);
                       gpu.rs makes dmabufs with Vulkan (also used by the dmabuf tests)
```

## How one frame is made

1. Clients commit buffers; the WM sends the requests of an update. Commits apply to the scene when smithay applies them (unless held, below); the WM's requests collect in a `Transaction` and apply all at once at `update_finish`, between two frames.
2. Frames are on demand and per output: a change asks the backend for a frame on every output, and the backend says when each output is due one (headless: its timer at its next refresh slot; DRM: after its CRTC's previous page flip; nested: at once, or at its window's frame callback for the frame it still shows).
3. `motion` advances every animated property to now, and the output's frame samples it at that output's presentation time (see Outputs). While anything moves, the next frame is asked for; once everything has settled, frames stop.
4. `damage` works out what changed on that output, as a region of pixels (see Damage below). If nothing did, no frame is painted there.
5. Passes run, inside that region only: compose, with the backdrop capture and the material pass between the surfaces that have glass (see Materials), then present into what the output's image misses.
6. The frame is handed to the backend. Frame callbacks and presentation feedback go out when it is shown.

The WM is never waited for inside this loop.

See Damage below for which pixels a frame repaints. The output scale is a real (fractional) value: global logical coordinates, from the output's origin, are multiplied by it and each quad edge is rounded to a whole output pixel, so a client drawing at the preferred fractional scale (with a viewport) maps one buffer pixel to one output pixel. Client pixels (shm or dmabuf, see Client buffers) are taken as sRGB-encoded with premultiplied alpha, decoded to linear light in the compose shader and blended in `Rgba16Float`. Each surface is one quad: its rectangle on screen (node position, box fitting, scale), its opacity (the node's, multiplied into each surface rather than into the node as a group, times the surface's `wp_alpha_modifier_v1`), its texture coordinates (an affine map: the viewport's source rectangle through the buffer transform, flipped for `Y_INVERT`) and an optional rounded clip with per-corner radii, evaluated per pixel. A node's translation is rounded to whole pixels, so settled nodes are sharp.

## Window management

`protocol/wm.rs` serves `limen_window_management_v1` (see `limen-protocols/docs/window-management.md`).

- **Trust.** In the session the window manager is handed in by the session launcher over the launcher channel (`--launcher-fd N`, role `w`, see The session lock and `protocol::launcher`): the launcher makes a socket pair each time it starts metator, sends one end to limen and gives metator the other as `WAYLAND_SOCKET` (wayland-client's `connect_to_env` takes it first). With a launcher channel limen binds no window-manager socket and prints `LIMEN_WM_DISPLAY=` empty, so no other process can become the window manager, before a restart or during one (with the socket, a process that connected early was served first when metator restarted). Without a channel (development, tests, a standalone limen) limen listens on a second socket for the window manager (`--wm-socket NAME`, default: the main socket's name with `-wm` appended; printed as `LIMEN_WM_DISPLAY=` at start). Clients handed in as `w` or accepted on that socket are marked privileged; `GlobalDispatch::can_view` shows the global only to them. A second bind gets `already_bound`. The socket serves one process at a time (by the peer's credentials): connections of the process whose clients are there are served, a connection of another process waits, unread, until all of them are gone (then the oldest waiting process is served), so a program that learnt the socket's name sees nothing there while the window manager runs, but it does become the next window manager if it connected before a restart: the socket is not a trust boundary against a process of the same user. The window manager must not hand its connection or the socket to the programs it starts (metator gives them the client socket and strips `WAYLAND_SOCKET`). `exit_session` is ignored while the session is locked.
- **Update sequence.** limen keeps what it last told the WM about each window, the output, the seat and each layer. After every dispatch, if the WM is idle and something differs (or a one-shot event such as a triggered binding is queued, or the WM sent `update_dirty`), limen sends the differences, then `update_start`. So state events never arrive during an update. Update-state requests go into the transaction; requests outside an update are `sequence_order`.
- **Holds**, each until the update that reported the thing is finished, or a timeout (`HoldTimeouts`, 300 ms by default; for a window's new buffer counted from the `update_start` that reports it, since the window manager cannot answer before it is told, and at most four times that from the commit, for a window manager stuck in an earlier update): a new window's initial configure; a window commit whose content size differs from the last one (a smithay commit blocker keeps the old buffer on screen; decorations committed after `sync_next_commit` are blocked until the same update and appear in the same frame; when either of the two still waits for its buffer at `update_finish`, an explicit-sync acquire point or a dmabuf's fences, limen keeps both held until it is ready (`Hold::deferred`, released by `wm_commit_ready` from the wait's event source), so a window and its frame are never apart; the buffer hold's timeout bounds it: when it fires it releases every hold deferred with it, and a deferred hold without a timer of its own (a synced decoration's) gets the buffer hold time); the seat's input after a triggered binding (queued, then replayed). An update open longer than 10 s gets `unresponsive`. A blocker holds the whole commit, not only the buffer: every double-buffered state of the surface (its material regions too, see Materials) waits and applies with it.
- **Nodes.** A node object takes effect with the next `update_finish` and starts shown, whether its window is new or was there before the WM bound; of an existing window it keeps position, size, scale, opacity, clip and stacking (not the motion parameters, which go back to the default), so a window the previous WM hid comes back with the next one. A never-placed window goes on top when its node takes effect. A destroyed node object leaves the node as it is (a direct mode ends with velocity 0) and a new one may be made at once. Decorations are attached at the request, shell surfaces shown once their node has taken effect.
- **No WM.** New windows that appear while no WM is bound are handled by limen's fallback policy: they are not shown until a WM places them; `--fallback-placement` puts them into columns instead (the step-1 behaviour, used by tests). When the WM goes away, windows keep their place, stacking and focus, holds are released, and a new WM is told the whole state in its first update: windows in stacking order (placed ones bottom to top, then never-placed ones by age), `current_node` and `current_clip` for every placed window (the targets the previous WM left and whether it is shown), the output with its connector name and identity (DRM: the connector, `DP-1`, and make, model and serial from the EDID; headless: `HEADLESS-1`, make `VictiDE`, model `limen headless`, no serial; nested: `NESTED-1`, `limen nested`), and `focused_window`.
- **Destroyed early.** A window, output, seat or layer object the WM destroys before limen said it is gone is not announced again to that WM; the window's entry stays, marked closed, until the window itself goes.
- **Motion.** Each node has position, box size, scale, opacity and clip as `motion::Animated` values. The default motion is a critically damped spring of stiffness 800/s² (about a third of a second for a few hundred pixels). Springs are solved in closed form and keep their velocity on a retarget; timed motion follows a cubic Bézier; direct mode freezes the position, takes positions from the WM and hands back to the spring with the release velocity.
- **Layers.** `protocol/layer.rs` arranges layer surfaces itself (smithay's `LayerMap` arranges in one pass in mapping order, so a bar created after a notification popup would not push it down) and gives the usable area. Placement does not depend on creation order: first the surfaces whose exclusive zone applies (> 0 and anchored to one edge, or to one edge and both perpendicular ones), layer by layer from overlay to background and within a layer in creation order, each placed in the area the ones before it left and taking its zone plus its margin on that edge from it, so on one edge the earlier is nearer the edge; a surface without a buffer is placed but reserves nothing. Then the others: zone 0 in the area that is left, -1 in the whole output. Any layer surface's creation, destruction or commit (mapping, unmapping, new anchors, size, margins or zone) and any change of the output arranges again; a configured surface whose size changed gets a configure, and the usable area the WM is told follows. The WM can override a layer's position or hide it. Background and bottom layers draw below the nodes, top and overlay above.
- **Input.** Key bindings are matched with xkbcommon before delivery (produced keysym minus consumed modifiers, or the level-1 keysym with exact modifiers; active modifiers are the effective ones without lock and mod2, consumed ones are xkb's default `XKB_CONSUMED_MODE_XKB`) in the layout that decides for the binding's keysym, with the keyboard's modifiers, so that a binding stays on the same physical key whatever layout is active: the first layout of the keymap if any of its keys produces the keysym, else the other layouts in keymap order, else a built-in `us` keymap; the current layout has no priority. So with `us,ru` Super+Shift+S (bound as `s`) and Super+period stay on their US keys in both layouts, a keysym only `ru` has binds on its `ru` key, `us,dvorak` keeps US positions while Dvorak is active (`dvorak,us` gives Dvorak positions), and a keymap of only `ru` uses US positions. The cases are in `input/keyboard.rs`. Only the key that completes a binding is withheld; modifier keys reach the focused client. A pointer binding's `pressed` carries the window under the pointer (hit-tested on what is drawn) and the position. With `set_pointer_tracking(windows)` the window under the pointer is compared with what was last reported after every dispatch (pointer motion and motion of nodes alike) and a change starts an update with `pointer_window`; not during a pointer operation. A pointer operation started with no button held is released at once. When one starts, the surface with pointer focus gets `wl_pointer.leave` and smithay's click grab of the press ends; buttons during the operation still go through smithay's pointer (with no focus, so to no client), so its idea of the held buttons stays true and the release that ends the operation leaves no grab behind. The operation's motion is measured from the press of the held button (`press_position`), reported as `pointer_op_started`; `move_requested` and `resize_requested` carry the same point.
- **Activation.** `protocol/activation.rs` serves `xdg-activation-v1`. A token is accepted if the client that made it has keyboard focus, made it with a serial of limen's seat no older than the last keyboard enter, the session is not locked, and it is used within 10 s; accepted requests reach the WM as `activation_requested`, others set the window's `urgent` flag (reported with `urgent`), which keyboard focus clears.
- **WM popups.** `get_popup` on a decoration or shell surface sets the xdg_popup's parent (as layer-shell's `get_popup` does in smithay) and places it again; `PopupManager` maps it on its first commit, and the scene draws the popups of decorations and shell surfaces with their node, above it. `xdg_popup.grab` on such a popup works as for clients' popups (keyboard to the popup, a press on another client's surface or on nothing dismisses it); when the grab ends, the keyboard goes back to what the WM focused, not to the popup's root (smithay's default, right for clients' popups whose root is the focused window). Keyboard focus follows the WM, except that an exclusive top or overlay layer surface takes it. A focused window is activated at once (its first configure already says so) but gets `wl_keyboard.enter` only once it has mapped. Pointer bindings and pointer operations drive drags. Hit testing uses where surfaces are drawn and their input regions (a click outside a CSD shadow's input region goes to what is below).

- **Views.** `window.get_view` makes a `limen_view_v1`, a node of its own in the stacking order (`scene::node::ViewNode`) that draws the window's surface tree again, from the same buffers, scaled into the node's box (`Owner::View`): not its decorations or popups, never hit by input, drawn while the window has a buffer whether its own node is shown or not (the window then gets frame callbacks), not while locked (only lock surfaces are drawn then), in output captures like any node, not in window captures.
- **What windows say beyond xdg-shell.** `modal`, `icon` (with each image copied into a memfd for `icon_image`) and `limen_window_manager_v1.bell` report what `protocol::shell_ext` keeps. `set_tag` stores a string on the window (`ToplevelNode::tag`), sent with `tag` to a window manager that binds later.

The session lock (see below) is told as `session_locked` / `session_unlocked`, in the next update (and in a new window manager's first update while locked); while locked no binding triggers, focus requests only change what focus returns to, the pointer position and the window under the pointer are not reported and no pointer operation starts. Every output of the layout has its own `limen_output_v1` (see Outputs); seats are never removed (there is one).

## Outputs

limen shows one global logical space on any number of outputs. The scene keeps the outputs of the layout (`scene/outputs.rs`), in the backend's order; the first is the *primary* output: where things go that belong to no output yet (a window before the window manager places it, the fallback placement, a layer surface that names no output). An output's area is its mode divided by its scale (rounded), rotated by its transform, at its position (`output::logical_area`, the same computation smithay's layer code uses).

**Settings and layout** (`output/management.rs`). Every output the backend has gets mode, scale, transform, position, enabled and VRR from, first to last: `wlr-output-management` (a tool changed it while limen runs; it stands until `limen.toml`'s `[[output]]` entries change), the command line (a headless spec's scale, transform and position; `--scale`; `--drm-mode` for every DRM output), `limen.toml` (the first `[[output]]` whose name, make, model and serial match), defaults (preferred mode, scale 1, upright, placed automatically, enabled, no VRR). `Limen::outputs_changed` applies them and lays the outputs out (`output/layout.rs`): a configured position is kept unless it overlaps an output placed before it; the others go, in order, into the leftmost free spot among x = 0 and the right edges of the outputs placed so far (a gap the positioned ones leave at x = 0 is filled first), top-aligned with the topmost placed output. A backend calls it on hotplug and new modes, the settings code on every change of `limen.toml`, the output-management protocol when a configuration is applied. An output that joins the layout gets its `wl_output` global; one that leaves loses it, its layer surfaces get `closed` (the shell makes new ones for the outputs there are), its surfaces get `leave`, its captures stop, the pointer is moved into the layout, the window manager hears `removed` and moves the windows that were on it (without one, the fallback placement lays them out again). VRR is the DRM property `VRR_ENABLED` where the connector is `vrr_capable`; on the headless and nested backends it is a no-op.

**Frames** (`Limen::output_due`, `render/frame.rs`). Each output renders on its own clock, with its own working image, damage tracker and glass backdrop images (`OutputRenderState`). A frame draws the surfaces that meet the output's area, from the output's origin at its scale, composed upright (the logical orientation) and turned into the mode's orientation by the present pass with the output's transform (all eight; the same rule as `wl_surface.set_buffer_transform`, so for 90 the upright frame's top-left corner is the mode's top-right). Where another output is within 128 logical pixels of an edge, the working image extends that far beyond the edge (`SEAM_MARGIN`) and composes what is there, so glass near a seam blurs and refracts what is on the other side exactly as one output spanning both would (a test compares two outputs with one twice as wide); without glass on the output, surfaces only in that margin are left out, so a change on the neighbour does not repaint this output. Past an edge with no neighbour the backdrop is mirrored, as before. A surface across a seam is drawn on both outputs, each part at its output's scale.

**Motion and clocks.** Motion is advanced to the shared "now" by every output's frame and sampled at that output's presentation time (`Backend::presentation_time`: the CRTC's predicted vblank on DRM, the frame's own time on the headless and nested backends). Springs and timed curves are closed-form, so sampling ahead equals advancing. Each output thus shows motion at its own refresh rate and its frames lie on one curve with every other output's; no output's frames are timed by another's clock (a test drives a 60 Hz and a 144 Hz output).

**What surfaces are told** (`protocol/surface.rs`). A drawn surface gets `wl_surface.enter` for every output that shows part of it and `leave` for the others. Its preferred scale (fractional and integer) is the highest scale among those outputs, so it is sharp everywhere and an output of lower scale shrinks it; its preferred transform is the transform of the output showing most of it. A surface not drawn (before its first buffer, hidden) is told the scale and transform of the output it would be on (its node's target, its layer's output, else the primary output), gets `enter` for that output once before its first buffer, and keeps its outputs while hidden. Frame callbacks and presentation feedback come from the output that shows most of a surface; layer and lock surfaces from their own output; the cursor surface and drag icon from the output under the pointer.

**Input and cursor.** The pointer is always in the layout: absolute positions and relative motion that would leave every output land on the nearest point of the nearest output, so the pointer crosses seams where outputs touch and slides along an edge where one is taller than the other instead of sticking in a corner no output covers. The cursor is drawn on every output its image meets, at that output's scale. Keyboard and pointer bindings do not depend on outputs.

**Per-output state elsewhere.** Layer surfaces are on the output their client asked for (else the primary one) and each output arranges its own layer surfaces and has its own usable area. Popups are constrained to the output that shows most of their window (the usable area) or of the decoration, shell or layer surface they belong to (the whole output). The window manager gets one `limen_output_v1` per output with its `wl_output` global, connector name, identity (make, model, serial), geometry, scale and usable area, and `removed` when it leaves; layer objects say their output; `fullscreen_requested` carries the output the client asked for. `xdg-output` gives each output's logical place and size. Each output is a capture source of its own (see [capture.md](capture.md)). The lock is per output (see The session lock).

**wlr-output-management** (`protocol/output_management.rs`). Every output the backend has is a head, enabled or not, with its modes (a headless output also takes any size as a custom mode), position, transform, scale, adaptive sync, make, model and serial. Changes from anywhere reach every bound tool after the next dispatch, then `done` with a new serial. A configuration must name every head; one with an old serial is `cancelled`; a mode of another head, a custom mode the backend cannot set, a scale outside 0.25–8 or every head off `failed`s. `wlr-randr` reads and changes outputs (tested where installed).

**Backends.** Headless: one output per spec (`--outputs 1280x720,1920x1080@1.5+1280+0`, `--output SPEC` repeated; spec keys `hz`, `transform`, `name`, `make`, `model`, `serial`); tests and the debug socket add, remove and change outputs while limen runs (`headless_add_output`, `headless_remove_output`, `headless_reconfigure`; `output-add`, `output-remove`, `output-set`). Nested: `--nested-outputs N` host windows, one output each ([nested.md](nested.md)). DRM: every connected connector with a CRTC ([drm.md](drm.md)).

**The debug socket**: `state` has `outputs` (name, area, scale, transform, mode, usable area, identity, frames, which is primary) and `layout` (the bounds); `output` is the primary one, as before. `screenshot PATH OUTPUT` writes one output's frame, `screenshot-layout PATH [SCALE]` the whole layout upright in one picture.

## Materials

A material region is a rounded rectangle (per-corner radii) in surface-local logical pixels, fractional (`wl_fixed`), with an opacity and a material: blur (a Gaussian σ, at most 64 logical px), refraction (depth and band width, each at most half the region's smaller side), frost, tint and rim light. Clients declare regions through `limen_materials_v1`; third-party programs get the same glass through `ext-background-effect-v1`. The compositor draws each region under the surface that declared it, in the same frame.

### Protocol state

`protocol/materials.rs` keeps a surface's regions in smithay's cached surface state (`SurfaceMaterials`, a `Cacheable`): every region request changes the pending list, and `wl_surface.commit` makes it current, so a synchronized subsurface's regions apply with its parent's commit like its buffer. The renderer reads only the current list. A live `limen_surface_materials_v1` is recorded in the surface's data map (the `already_exists` check); region objects hold their parent materials object and become inert when it or the surface is destroyed, and the state goes away with the surface.

High contrast is `Options::high_contrast` (`--high-contrast`, which keeps it on) or `[appearance] high_contrast` of the shared `victi.toml` (read at start and watched, `Limen::apply_shared_config`); `Limen::set_high_contrast` switches it live, sends `contrast` (with the fill colour, `HIGH_CONTRAST_FILL`, sRGB `#202020`) to every bound manager and withdraws the blur capability of `ext-background-effect` (whose regions then draw nothing). The settings code calls it when `victi.toml` changes. `reduced_motion` there makes the compositor's default motion a cut (`MotionConfig::resolve`), whatever `limen.toml`'s `[motion]` says; motion a window manager asks for explicitly is left to it.

`ext-background-effect-v1` comes from `wayland-protocols` (the `staging` feature, which smithay 0.7 already enables). Its blur region (a `wl_region`, double-buffered the same way) is cut into non-overlapping rectangles, each drawn as a square-cornered region with σ = 14 logical pixels and nothing else.

### The backdrop: a Gaussian ladder

`render/passes/backdrop.rs`. A *capture* copies the working image (everything composed so far, linear light, `Rgba16Float`) into a sharp base and builds a ladder of blurred images: step `k` is the base blurred by a Gaussian of σ = √2^k output pixels (1.41, 2, 2.83, ... 128), half an octave apart. The steps live in two mip chains (chain A: σ = 1.41·2^j at mip j; chain B: σ = 2·2^j), so each step is stored at a resolution where its σ is 1.3–1.9 texels. Each step is made from the one below by a separable Gaussian with the variance difference (Gaussians compose by adding variances), and going down an octave is folded into the passes. The kernels are exact sampled Gaussians, applied as bilinear pairs.

Why this and not dual Kawase: Kawase is cheaper but has no σ; its strength comes in iteration counts with an empirical mapping and its kernel is not Gaussian. The ladder gives a Gaussian of the requested σ for every region:

- a region's σ falls between two steps; the material pass reads both and mixes them with the weight that gives exactly the requested variance. Two Gaussians half an octave apart mix into a kernel within 5% (of its peak) of the true Gaussian, and within 0.03 (absolute) of its frequency response everywhere; on a step it is exact;
- levels are read with a cubic B-spline (four bilinear fetches). The stored σ is lowered by the B-spline's own variance (1/3 texel²), so what a region sees has exactly the step's σ, smoothly (C²) interpolated: no blockiness when a coarse level is magnified;
- every stored level is band-limited (response below 3·10⁻⁴ at its Nyquist frequency), so a coarse level does not alias: content moving under the glass by a pixel moves the blur by a pixel, without shimmering (a test checks this on the coarse levels);
- everything is in linear light: bright areas bloom as they should and dark edges get no halos. Past the edge of the output the content is mirrored.

A capture computes only what its regions read: chain A down to the highest step, the B levels that are sampled, and when nothing reads the full-resolution steps (any blur from 2.83 px up) the first octave straight from the base. It runs inside a scissor rectangle: the union of the areas its regions sample, grown by the reach of every pass. The textures are padded to a multiple of 64 pixels, so every mip is exactly half the one above.

### The material pass

`render/passes/material.rs` and `shaders/material.wgsl` draw one instance per region, over its bounds clipped to the surface:

- shape: signed distance to the rounded rectangle (per-corner radii, clamped CSS-style so adjacent radii fit their side); the coverage `clamp(0.5 − d, 0, 1)` antialiases the edge;
- refraction: within the band the glass is a circular bevel whose tilt grows from 0 at the band's inner side to θ_max at the edge. A vertical view ray bends by Snell's law (index 1.5) and reaches the backdrop further inside, displaced in proportion to tan(θ − asin(sin θ / n)), normalized to `depth` at the edge. θ_max is chosen per region so that the displacement never grows faster than 0.8 px per pixel: the edge magnifies what is behind it, strongly, like a thick glass edge, but never folds it into a mirrored copy (a vertical bevel always would). The direction is the gradient of a distance field whose corner radii are at least the band width, so it is continuous around corners and there are no seams; the band is limited to half the region's smaller side. Red and blue use indices 1.485 and 1.52 (a faint dispersion fringe). If a client asks for a depth the band cannot take without folding, the blur is widened where the backdrop is squeezed, so the edge does not alias;
- blur: the two ladder steps around the region's σ (see above);
- frost: more blur (σ grows by 14 logical px at frost 1) and a share of the light (up to 45%) scattered into a wide halo (σ at least 28 logical px). No noise: frosted glass here is diffusion only;
- tint: `mix(backdrop, tint, alpha × amount)` in linear light;
- rim light: white added in linear light along the inside of the edge over the rim width, falling off quadratically, at most 0.55 × intensity of full white where the edge faces the light (from above, slightly left), a quarter of that on edges at a right angle to the light and 0.65 of it on the opposite edge;
- dither: static triangular noise per output pixel, under one step of the output's 8-bit sRGB encoding at the colour's own level, only inside glass, so smooth dark gradients do not band.

In high contrast every region is an opaque fill of one colour, `HIGH_CONTRAST_FILL` (dark grey, sRGB `#202020`, which the `contrast` event tells clients so they pick readable text), whatever its tint, drawn by a pipeline that has no backdrop bound; no capture is taken. The region's and the node's opacity still apply.

### Where glass goes in a frame, and glass on glass

`material::plan_layers` turns the stacking order into steps: compose the surfaces below the first surface with glass, capture, draw its regions, compose up to the next surface with glass, and so on. Every region sees exactly what is drawn before its surface, including lower glass. The rule for captures:

1. the first capture is taken right below the lowest surface with glass;
2. a higher surface with glass reuses the latest capture when nothing drawn since that capture (surfaces and glass) overlaps the area its regions depend on (the regions grown by the refraction depth and 3.5 σ). The capture is then exactly what is behind the surface, so the reuse is free and exact: glass windows side by side cost one capture;
3. otherwise a new capture is taken right below that surface, limited to the area its regions sample: a glass popup over a glass window costs a small second capture, and sees the window and its glass;
4. after 4 captures in one frame, further surfaces reuse the latest one. That is the one inexact case: such glass does not see what was drawn between that capture and its surface.

Regions of one surface share one capture and do not see each other, as the protocol says.

The plan works on the surfaces in the order the scene draws them (see below), so the rule holds across layers and windows alike: a glass bar on the top layer over a window with a glass frame sees the frame's glass and the window, and takes a second capture for it; the same bar with the windows away from it reuses the frame's capture.

### Glass in the scene

Any surface the scene draws can have regions: a window's content, its subsurfaces and popups, its decorations, shell surfaces, layer surfaces. `Scene::visible_surfaces` lists them back to front (background and bottom layers; per node in stacking order its decorations below, the content and subsurfaces, decorations above, popups; top and overlay layers), each with the rectangle it covers on screen, its node's opacity and clip. `frame::prepare_surface` hands exactly that mapping to `material::surface_glass`, so the glass is placed like the surface's pixels:

- position, box fitting and scale: a region at (x, y, w, h) in the surface's logical coordinates lands at the surface's on-screen origin plus (x, y, w, h) times the surface's on-screen size over its logical size, per axis. Blur σ, radii, refraction and rim width scale by the mean of the two factors. While a spring moves a node, every frame recomputes this from the node's current box, so glass moves with its surface frame by frame; the rounding of a node's position to whole pixels applies to both;
- opacity: the node's opacity times the region's own (`set_opacity`) multiplies the region's coverage, as the node's multiplies the surface's colour; at opacity 0 nothing is drawn;
- clip: the node's rounded clip cuts the region's bounds to its rectangle and its coverage per pixel, with the same signed distance and antialiasing as the compose shader, so glass and content share the edge. As the protocol says, the clip applies to the content (and its subsurfaces) only; decorations and popups, and their glass, are not clipped;
- show and hide, stacking: a hidden node, an unmapped window or a hidden layer is not in the list, so neither is its glass. With no glass in a frame, `encode_layers` is the compose pass alone: no capture, no material pass.

Region state is double-buffered with the surface (`SurfaceMaterials` is in smithay's cached state), so the commit holds of the window manager hold it too: smithay commits every cached state of a surface into the same transaction, and a blocker delays the whole transaction. A window that commits a new size together with regions for that size, held until the window manager has seen the size, keeps showing its old buffer and its old regions; at `update_finish` both change in the same frame, and so does a decoration redrawn after `sync_next_commit` with its regions. A region request sent while a commit is held changes only the pending state, which the client's next commit takes.

### Damage

Glass spreads damage: a region's pixels depend on what is behind it within its sample area grown by its capture's margin (which bounds every pass of the ladder), so a region reading anything repainted is drawn again, and the capture it reads is taken again over the area its regions need, which is repainted too (it must hold what is behind the glass at that moment), until nothing more is added (see Damage and occlusion, below). Two exceptions keep glass cheap: a lone capture the last frame left in the pyramid is drawn from as it is while nothing behind it changed (a clock on a glass bar), and brought up to date where something did (a cursor blinking near the bar): the changed rectangles are copied into the base again and each ladder step computed again where it can differ, with the same values a full capture gives wherever that is exact.

### Costs

Measured on the RTX 4060 by `tests/perf` (`docs/performance.md`, which has the table and how to rerun it): a glass bar whose backdrop does not change costs nothing per frame beyond the pixels repainted under it; one with a change behind it costs an update of the ladder around the change. The ladder textures take about 4.7 times the size of the working image per output (78 MB at 1920x1080); they are made on the first capture.

## Damage and occlusion

`render/damage.rs`, `render/frame.rs`, `passes/material.rs::plan_repaint`.

- **What changed.** A frame is described surface by surface (identity, buffer contents, where it lands, texture coordinates, opacity, clip, glass); comparing two descriptions gives a region of pixels: a surface that appeared, went away, moved, faded, was clipped differently, changed its glass or its place in the stacking order (it is not in the longest run of surfaces that kept their order) damages where it was and is; one with new contents damages what its client damaged (`wl_surface.damage`/`damage_buffer`, accumulated since the commit this output last drew; smithay keeps four commits), mapped through viewport, buffer transform and scale and grown by a texel of filtering; a new size, transform or background repaints in full. The cursor is a quad like the others. The region is at most 16 disjoint rectangles (neighbours merge into bounding boxes).
- **Repaint.** Each quad, glass region and the background (a scissored fill of the background rounded to half floats; a clear when everything is repainted) is drawn inside the region's rectangles only; quads opaque everywhere are drawn without blending. The present pass writes into the output's image only what it misses: the region, and what the frames since the image was last drawn changed (buffer age: 1 for the headless and nested frame images, the swapchain's age on DRM, history of four frames; unknown ages present in full). A window captured alone has its own working image and damage the same way.
- **Occlusion.** From the top of the frame down, the parts of quads, regions and the background that an opaque quad above covers (no alpha, or the client's opaque region shrunk by a texel where scaled; opacity 1; inside the clip, without rounded corners) are not drawn, unless a capture in between reads them; a capture none of whose regions is drawn is not taken. The cover never grows beyond what is opaque.
- **Rejected frames.** A frame the GPU rejects (a validation or out-of-memory error) was never drawn: it is forgotten (damage, history, the kept capture) and drawn again in full, then without the client surfaces that changed, then without any; see `docs/gpu-errors.md`. Every scissor and copy rectangle goes through one choke point that clips it to its texture (`passes::checked`; a debug build asserts it was inside already).
- **Buffer ages.** The history has one entry per frame of the output's swapchain; a frame drawn into an image outside it (the DRM backend's off-screen fallback, `RenderTarget::chained`) carries its damage into the next swapchain frame instead of taking an entry. The headless backend can simulate a swapchain of 2 to 4 images with real ages (`LIMEN_TEST_SWAPCHAIN`), so ages 2 and 3 are drawn and checked without a display.
- **Exactness.** Every repainted pixel gets what a full repaint gives it, byte for byte: per-pixel computations do not depend on scissors, captures copy exactly what they read, and the background is written as the same half floats by a clear and by the fill. `LIMEN_VERIFY_DAMAGE=1` renders every frame a second time in full (nothing skipped or kept) and compares working image and output image byte for byte, panicking on a difference; every test target passes in that mode on lavapipe and on the RTX 4060, also with a simulated three-image swapchain (`LIMEN_TEST_SWAPCHAIN=3`), where every presented image of age 2 or 3 is compared too.
- **Who is told.** Capture clients get the damage since their last frame (`capture.md`), the nested host the frame's damage (shm presentation), the DRM backend's buffer age the history.
- **Uploads.** An shm surface's texture is reused while its size stays, and only what the client damaged since the contents it holds is uploaded.

## Client buffers

`render/import.rs` turns a surface's current buffer into a `SurfaceTexture` (a bind group for the compose pass, its size, whether alpha is ignored, whether rows are upside down). Nothing after it knows where the pixels came from.

- **wl_shm** (`Argb8888`, `Xrgb8888`): copied into a `Bgra8Unorm` texture, reused while the size stays. A buffer wider or taller than the device's textures (`max_texture_dimension_2d`) is not imported: its surface draws nothing, and the same buffer contents are not tried (or logged) again; such a texture was invalid and made wgpu refuse every frame that sampled it, freezing the screen. A dmabuf that large fails at creation (`failed`, or `invalid_wl_buffer` for `create_immed`).
- **dmabuf** (`zwp_linux_dmabuf_v1`): sampled where it is, in the client's memory (`render/dmabuf.rs`, `protocol/dmabuf.rs`).

### What is offered

At start the renderer asks the Vulkan device what it can import. For every DRM format limen understands, the modifiers come from `VkDrmFormatModifierPropertiesListEXT` (those that can be sampled with linear filtering); a modifier is kept if `vkGetPhysicalDeviceImageFormatProperties2` (with `VkPhysicalDeviceImageDrmFormatModifierInfoEXT` and `VkPhysicalDeviceExternalImageFormatInfo` for `DMA_BUF`) says an image with it can be imported, which also gives the largest size. Nothing is written down by hand. The global (version 5) has a default feedback: the main device and the one tranche's target device are the render node named by `VK_EXT_physical_device_drm`, the format table is that list. On the RTX 4060 (driver 620.73.04) every format gets 7 modifiers (NVIDIA block-linear layouts such as `0x300000000606014`).

A device without a DRM node (lavapipe) gets no global, so clients there use wl_shm; `--no-dmabuf` does the same on purpose. lavapipe does have the dmabuf import extensions, but a feedback needs a main device, and nothing would allocate for it.

Formats: `ARGB8888`, `XRGB8888`, `ABGR8888`, `XBGR8888` (as `B8G8R8A8_UNORM` and `R8G8B8A8_UNORM`) and `ABGR2101010`, `XBGR2101010` (`A2B10G10R10_UNORM_PACK32`). Like shm, the pixels are sRGB-encoded with premultiplied alpha: the image is created with a UNORM format and the compose shader decodes, so a dmabuf and an shm buffer with the same bytes give the same picture (a test checks it, byte for byte, for every format). Not yet:

- `ARGB2101010`/`XRGB2101010`: `A2R10G10B10_UNORM_PACK32` has no wgpu format. It needs the image created as `A2R10G10B10` with `MUTABLE_FORMAT`, viewed as `A2B10G10R10` (same size class) and red and blue swapped in the shader (a flag per quad, like `opaque`).
- fp16 (`ABGR16161616F`, `Rgba16Float`): the import is the same, but what the values mean (sRGB-encoded in 0..1, or linear scRGB beyond it) is for the colour-management protocol to say; today the shader would clamp to 0..1. HDR clients come with that protocol.
- YUV (multi-planar formats, `VkSamplerYcbcrConversion`), and buffers whose planes are in different dmabufs (`VK_IMAGE_CREATE_DISJOINT_BIT`, memory bound per plane). Planes that share one dmabuf (compression metadata planes) are imported.

### Import

When a client creates a buffer (`create` or `create_immed`), it is imported at once, so a failure answers the request: `failed` for `create`, the protocol error `invalid_wl_buffer` for `create_immed` (smithay's), `incomplete` when the plane count does not fit the modifier. A format or modifier that was not offered, a size beyond the device's, a fd that is no dmabuf, or a Vulkan error are failures, never a crash.

An import creates a `VkImage` with `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT`, the client's modifier and plane layouts (`VkImageDrmFormatModifierExplicitCreateInfoEXT`: offset and stride per plane), sampled usage only, and binds the dmabuf as its dedicated memory (`vkGetMemoryFdPropertiesKHR`, `VkImportMemoryFdInfoKHR` with a duplicate of the fd). The image goes to wgpu with `hal::vulkan::Device::texture_from_raw` (wgpu-hal then owns image and memory) and `wgpu::Device::create_texture_from_hal`. wgpu-hal's own `texture_from_dmabuf_fd` is not used: it takes one plane only.

Each `wl_buffer` is imported once: the textures live in a cache keyed by the dmabuf, until the client destroys the buffer (`BufferHandler::buffer_destroyed`). A client that cycles through a swapchain reuses its imports; it can draw into a buffer again and the next commit shows the new pixels, since nothing is copied.

### Ownership

The texture is handed to wgpu in the `RESOURCE` state (`create_texture_from_hal` takes an initial state in wgpu 30), so wgpu never records a barrier for it: it is only ever sampled. Around every frame that samples dmabufs, limen adds two command buffers of its own to the same `Queue::submit`: before the frame, an acquire from `VK_QUEUE_FAMILY_FOREIGN_EXT` to `SHADER_READ_ONLY_OPTIMAL` (from `UNDEFINED` the first time, from `GENERAL` after), after it a release back to the foreign queue family in `GENERAL`. Between frames the client's driver owns the image. The device is opened with `VK_EXT_queue_family_foreign` for this (`render/device.rs`; without it, `VK_QUEUE_FAMILY_EXTERNAL`). The barriers are recorded through `CommandEncoder::as_hal_mut` on encoders of their own: wgpu 30 panics when one encoder mixes its own API and raw recording.

### Lifetime and release

A dmabuf is the client's memory, so the client must not get it back while a submitted frame may still read it. The surface's texture holds smithay's `Buffer` for the attachment, whose last drop sends `wl_buffer.release` (and signals the release point of explicit sync). When a commit replaces or removes the surface's buffer, the old texture goes to the `Retirement`: it is dropped once the GPU has finished every frame submitted until then (`Queue::on_submitted_work_done`, polled after every dispatch and by a 1 ms timer while something waits). So a client gets its buffer back after the GPU is done reading it, not when the read was merely asked for, which matters on drivers without implicit fences. This also happens while a surface is not drawn (hidden, unmapped), and when the surface is destroyed (a destruction hook retires its texture; it used to go with the surface at once). On a lost device every waiting buffer goes back at once.

A buffer destroyed while it is shown stays on screen: the import holds the dmabuf, the surface keeps its texture until it gets a new buffer, and only the cache forgets it.

### Synchronisation

A commit that attaches a dmabuf is held (a smithay commit blocker; the surface keeps showing its previous buffer and state) until the buffer is ready to be read:

- with `linux-drm-syncobj-v1` (`wp_linux_drm_syncobj_manager_v1`, offered when dmabufs are and the render node supports `DRM_IOCTL_SYNCOBJ_EVENTFD`; `--no-explicit-sync` leaves it out): until the acquire point is signalled, waited for with an eventfd on the timeline in the event loop (each wait is kept with its surface and removed with it; at most eight commits of a surface wait at once, a ninth is not held back, so a client cannot pile up fds in the compositor);
- otherwise: until the dmabuf's implicit fences are signalled, by polling the dmabuf fd for reading (what `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` with `DMA_BUF_SYNC_READ` would hand out as a sync file).

The release side is the same for both (above): after the GPU.

On NVIDIA the second way waits for nothing: the proprietary driver attaches no fences to the dmabufs it renders into (checked by hand: a sync file exported with `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` right after submitting a 256 MB copy into a Vulkan-exported dmabuf was already signalled; kernel 7.3, driver 620.73.04). A client there must either wait for its own rendering before it commits (scaena and the stub client do: they wait for the GPU, then attach) or use explicit sync, which is what NVIDIA's own Wayland drivers use when the compositor offers it.

### Explicit sync: what is done and what is next

Done: the protocol (smithay's `DrmSyncobjState` on the render node), the acquire point as a CPU-side wait before the commit applies, the release point signalled when the GPU has finished the frames that read the buffer. A test drives it with real DRM timelines: a commit whose acquire point is not signalled does not show, signalling it shows the buffer, and the replaced buffer's release point is signalled after that, not before.

Next, when it pays:

1. GPU-side acquire. Instead of holding the commit until the acquire point is signalled, apply it at once and let the frame's submission wait: export the point as a sync file (`DrmSyncPoint::export_sync_file`, `DRM_IOCTL_SYNCOBJ_TRANSFER` and `HANDLE_TO_FD` with `EXPORT_SYNC_FILE`), import it as a temporary payload of a binary `VkSemaphore` (`VK_KHR_external_semaphore_fd`, `SYNC_FD`), and add it with `hal::vulkan::Queue::add_wait_semaphore` (stage `FRAGMENT_SHADER`) before the frame's `Queue::submit`. It saves up to a frame of latency for clients that commit before their GPU work is done, at the cost of a frame that may wait on a slow client; the CPU-side wait keeps a slow client from delaying everyone's frame, which is why it is kept as the default for now.
2. GPU-side release. Instead of signalling the release point from the CPU when `on_submitted_work_done` fires, signal a binary semaphore from the frame (`Queue::add_signal_semaphore`), export it as a sync file (`vkGetSemaphoreFdKHR`) and import it into the release point (`DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE` with `IMPORT_SYNC_FILE`, then `TRANSFER` to the point). Same result, without the CPU poll.
3. For implicit-sync clients on drivers with fences: import that same sync file into each sampled dmabuf as a read fence (`DMA_BUF_IOCTL_IMPORT_SYNC_FILE`), so a client that reuses a buffer early waits in its driver. Not needed while releases wait for the GPU.

Both stage a semaphore on wgpu-hal's queue, which hands it to the next submission of any thread: stage and submit under `GpuDevice::submission_lock`, as the DRM backend's sync file does (`SyncFdExporter::submit`).

Both 1 and 2 need `VK_KHR_external_semaphore_fd` in `render/device.rs`'s optional extensions; the DRM backend needs it anyway for `IN_FENCE_FD`.

## The session lock

`ext-session-lock-v1` (smithay's `session_lock`, with limen's own dispatch of `ext_session_lock_v1`), in `protocol/lock.rs`; the scene's side in `scene/lock.rs`. The lock program is VictiDE's `victi-lock` (`victi-shell/lock`). Who may lock is below (The lock program); the whole lock as an attacker sees it is in [lock-security.md](lock-security.md).

**What is shown.** From the moment a lock is asked for until a valid unlock, `Scene::visible_surfaces` returns, for each output, only the newest live lock surface made for it and its subsurfaces, at the output's origin and clipped to the output, and the frame's background is black. The rule lives in `scene`, not in the protocol handler, so no other code path can show a window: compose, glass captures, hit testing, screenshots and frame records all read that list. Windows, shell surfaces, every layer (background to overlay) and popups are left out; a lock surface without a buffer yet, or an output without a lock surface, shows black. Lock surfaces may have glass; it sees only what is drawn before it (black, and lower lock surfaces). When a lock starts and when it ends, the renderer forgets its earlier frames (`Backend::forget_frames`: a full repaint, and the glass backdrop images, which keep pixels outside the area a capture writes, are dropped), so no later frame can read a session pixel from them. Session windows get frame callbacks at most once a second while locked.

**`locked`.** The first frame submitted after the lock began has a number (`Backend::frames_submitted`); `locked` is sent once `Backend::frame_shown` says that frame (or a later one) is on the screen, or is sure to be the first thing the output shows when it shows anything again:

- headless: at once; an unplugged output counts as covered (it gets a newly drawn frame when it comes back);
- DRM: at its page flip; a disconnected output counts as covered; one powered off by DPMS waits until it is on and flipped;
- nested: when the host's `wp_presentation_feedback` says it was presented (else at the frame callback of the commit); while the host says the window is `suspended` (xdg-shell 6), once it is committed, since the host shows the last committed buffer when it shows the window again. A window the host hides without saying so waits for a real presentation, like DPMS. When a lock starts the nested backend commits the lock frame without waiting for the host's frame callback (where presenting never waits in the driver: shm, WSI Mailbox or Immediate), so a hidden window already holds the lock when it is shown.

A frame submitted before the lock may still be shown before `locked`; none after it shows the session.

**Who may lock and unlock.** smithay's handler calls `SessionLockHandler::unlock` even after posting `invalid_unlock`, and does not say which lock asked, so limen dispatches `ext_session_lock_v1` itself: `unlock_and_destroy` is passed on only from the current lock after `locked` was sent; any other is `invalid_unlock` and changes nothing. A lock asked for while the current lock's client is alive is refused (`finished`), and its lock surfaces are never configured or shown. The lock client going away, or destroying its lock without unlocking (smithay posts `invalid_destroy` after `locked`), leaves the session locked and black; a new lock (of a client that may lock, below) then takes over and is told `locked` as soon as the outputs are covered (at once if they already are). A lock that took over may unlock only after a key reached one of its lock surfaces (an `unlock_and_destroy` before is `invalid_unlock` and changes nothing): a client that waited for the lock program to die cannot lock and unlock in one go.

**The lock program.** Who may see `ext_session_lock_manager_v1`, lock and take over (`protocol::lock::may_lock`):

| limen started | sandboxed client (security context) | other client | the launcher's lock program |
|---|---|---|---|
| with `--launcher-fd` (the session) | no | no | yes |
| with `--launcher-fd --allow-any-lock-client` | no | yes | yes |
| without a launcher channel (standalone, tests, other sessions) | no | yes | (none) |

The session launcher is the only process that can create the lock program's connection: it holds one end of the launcher channel (`protocol::launcher`, `--launcher-fd N`, an inherited Unix socket limen marks close-on-exec at once), makes a socket pair for each lock program it starts, sends one end to limen with the role byte `l` and gives the other to the program as `WAYLAND_SOCKET`. A process that learnt every socket name in `$XDG_RUNTIME_DIR` still has no way in: there is no path. The rule while "locked and the lock program is dead": only a client of a role that may lock takes over, so in the session only the next lock program the launcher starts. Without a launcher channel any unsandboxed client may lock and take over, as with other compositors; the take-over still needs a key before it can unlock. What victi-session and victi-lock must change for this is in [lock-security.md](lock-security.md#what-other-programs-must-do).

**Captures.** `Limen::capture_policy` (`capture/mod.rs`) is `LockSurfacesOnly` while locked: output captures are the composed frames, so they show only the lock; window captures are black; captures already on the GPU when the lock starts are cancelled before anything is handed out (`capture_poll` runs as the lock starts). See [capture.md](capture.md#privacy-and-the-session-lock).

**Input.** One invariant, kept at one point: while locked a surface may have the keyboard only if it is a live lock surface of the lock that holds the session (`Limen::allowed_keyboard_target`); every `wl_keyboard.enter`, `key` and `modifiers` event limen sends passes through `input::focus::KeyboardFocus`, which checks it (and panics in debug builds if anything upstream broke it), and before every key and after every dispatch `Limen::lock_guard_keyboard` ends any keyboard grab (popup or input method: none is legitimate while locked) and moves the focus off any other surface. No popup grab, drag, interactive move or resize, input-method keyboard grab or accepted activation token is granted while locked, and outside the lock each of them needs the serial of a press delivered to the asking client itself (`ClientProtocols::is_press_for`), not just any recent press of the seat. On lock: keyboard grabs end, then pointer grabs (in that order, so that a popup's ending pointer grab cannot hand the keyboard back to the popup's window), a pointer operation ends, keyboard focus goes to the output's lock surface once it shows a buffer (nowhere before; keys typed since the lock began are kept for it until then, at most 64 events, and given to it in order when it has its buffer; a key held from before the lock is never among them; they are kept only for the lock client that holds the session while they are typed: forgotten when it goes away or another lock takes over, never given to another client, and with no live lock client, the black screen after the lock program died, a key is not kept at all), pointer focus to whatever lock surface is under the pointer. Key and pointer bindings do not match while locked; the window manager hears neither the pointer position nor the window under the pointer (pointer tracking pauses) and cannot start a pointer operation. The DRM backend's VT switch keys (Ctrl+Alt+Fn) still work; Ctrl+Alt+Backspace does not stop limen while locked (from a console login it would hand the VT to the user's shell). Focus set by the window manager while locked is kept and comes back on unlock.

**Outputs.** Each output shows its own lock surface. Lock surfaces are configured to their output's logical size, and again whenever it changes (a new mode or scale, another monitor on the connector). A lock surface for an output that left the layout is not shown. `locked` waits for the first locked frame of every output of the layout (an output that joins before `locked` is waited for too). An output plugged in while locked is black until the lock client gives it a lock surface with a buffer. The keyboard goes to a lock surface with a buffer: the one it is on while it can keep it, else the one of the output under the pointer, else the first.

**Idle.** `ext-idle-notify-v1` (smithay's): every input event from a backend is activity. `zwp_idle_inhibit_manager_v1`: an inhibitor counts only while its surface is drawn, so one on a window hidden behind the lock does not keep the session awake; this is looked at after each frame and when inhibitors come and go.

**Security.** What the lock guarantees against which attacker, where each guarantee is enforced and tested, and what is left open: [lock-security.md](lock-security.md).

**The debug socket** shows the lock in `state` (`lock`: `locked`, `confirmed`, `client`, the lock surfaces with their output, configured size and buffer size, `takeovers`).

Not done: lock before sleep is the lock program's (logind's `PrepareForSleep` delay inhibitor, a follow-up in `victi-lock`); an output powered off by DPMS while a lock starts delays `locked` until it is on again.

Screen capture asks `Limen::capture_policy()` what it may see: while a lock is held it must return `LockSurfacesOnly`, which makes window captures black and cancels captures still on the GPU; output captures go on, since they are the composed frames (see [capture.md](capture.md)).

## Screen capture

`ext-image-copy-capture-v1` (with `ext-image-capture-source-v1` and `ext-foreign-toplevel-list-v1`) and `wlr-screencopy-unstable-v1`, for outputs and single windows, into shm buffers (one readback) or dmabufs (drawn in place), converted from the working image by the present pass, so a capture equals what the output shows. `victi-portal` turns them into PipeWire streams. Details in [capture.md](capture.md).

## Output to DRM with wgpu

wgpu's swapchain targets a window system, not DRM. limen allocates the output images itself, wraps them as wgpu textures through wgpu-hal, renders into them with the normal pipeline, and gives them to KMS as framebuffers. The details, what was proven on the RTX 4060 without a display, and the first-run procedure are in [drm.md](drm.md). In short:

- Device: `GpuDevice::from_adapter` on the adapter whose `VK_EXT_physical_device_drm` node is the card; `VK_KHR_external_semaphore_fd` is one of `OPTIONAL_EXTENSIONS`.
- Images: a `VkImage` with `DRM_FORMAT_MODIFIER_EXT` tiling and the modifiers both the primary plane (`IN_FORMATS`) and Vulkan support, dedicated exportable memory, exported with `vkGetMemoryFdKHR`, modifier and plane layout read back, wrapped with `hal::vulkan::Device::texture_from_raw` and `create_texture_from_hal`. Fallback: GBM buffers imported with `texture_from_dmabuf_fd`. Three per output.
- Ownership: after a frame the image is released to `VK_QUEUE_FAMILY_FOREIGN_EXT` in `GENERAL`, before the next frame it is acquired back, as for client dmabufs.
- Sync: a binary `SYNC_FD` semaphore added to the frame's last submission (`hal::vulkan::Queue::add_signal_semaphore`, under the device's submission lock, so that no other thread's submission takes it), exported with `vkGetSemaphoreFdKHR`, is the plane's `IN_FENCE_FD`; without it limen waits for the GPU (at most 2 s) before the commit.
- KMS: atomic only, one primary plane per CRTC, a `TEST_ONLY` ladder before the first modeset; page-flip events drive the frame clock and presentation feedback.
- wgpu's own `drm` feature (`SurfaceTargetUnsafe::Drm`, `VK_EXT_acquire_drm_display`) hands the CRTC to the Vulkan driver (no atomic commits of our own, no VRR control, no direct scanout) and is not used.

## Client protocols

Everything a program talks to besides the window manager. smithay implements most of them; limen's code is in `protocol/` (one module per group, held in `Limen::clients`) and decides where things are drawn, who gets input and what is privileged.

| Protocol | Version | Notes |
|---|---|---|
| `wl_compositor`, `wl_subcompositor` | 6, 1 | preferred buffer scale (rounded up) and transform; `wl_surface.enter`; desynchronized subsurfaces take their position with the parent's commit |
| `wl_shm` | 2 | `ARGB8888`, `XRGB8888` |
| `zwp_linux_dmabuf_v1`, `wp_linux_drm_syncobj_manager_v1` | 5, 1 | on a GPU with a DRM node (see Client buffers) |
| `wl_output`, `zxdg_output_manager_v1`, `wp_presentation` | 4, 3, 2 | one global per output of the layout, coming and going with it |
| `zwlr_output_manager_v1` | 4 | every output the backend has, enabled or not; configurations applied live (see Outputs); not for sandboxed clients |
| `wl_seat` (keyboard, pointer, touch) | 9 | keymap and repeat from the settings |
| `xdg_wm_base` | 6 | popups: constraints against the usable area, grabs, nested popups, reposition |
| `zxdg_decoration_manager_v1` | 1 | the window manager decides |
| `zwlr_layer_shell_v1` | 4 | popups of layer surfaces; not for sandboxed clients |
| `xdg_activation_v1` | 1 | reported to the window manager |
| `wp_viewporter` | 1 | crop and scale |
| `wp_fractional_scale_manager_v1` | 1 | `preferred_scale` = output scale × 120 |
| `wp_single_pixel_buffer_manager_v1` | 1 | 1×1 textures |
| `wp_alpha_modifier_v1` | 1 | multiplies the surface's opacity |
| `wp_content_type_manager_v1` | 1 | stored (`surface::presentation_hints`) for the backend |
| `wp_tearing_control_manager_v1` | 1 | own implementation; stored for the backend |
| `wp_cursor_shape_manager_v1` | 2 | on both sockets |
| `wl_data_device_manager` | 3 | clipboard; drag and drop with an icon |
| `zwp_primary_selection_device_manager_v1` | 1 | |
| `zwlr_data_control_manager_v1`, `ext_data_control_manager_v1` | 2, 1 | privileged |
| `zwp_pointer_constraints_v1`, `zwp_relative_pointer_manager_v1` | 1, 1 | |
| `zwp_pointer_gestures_v1` | 3 | swipe, pinch, hold from libinput |
| `zwp_keyboard_shortcuts_inhibit_manager_v1` | 1 | active at once |
| `zwp_text_input_manager_v3`, `zwp_input_method_manager_v2`, `zwp_virtual_keyboard_manager_v1` | 1, 1, 1 | input method and virtual keyboard privileged |
| `xdg_wm_dialog_v1` | 1 | modality reported to the WM |
| `xdg_toplevel_icon_manager_v1` | 1 | own implementation (copies the icon); reported to the WM |
| `zxdg_exporter_v2`, `zxdg_importer_v2` | 1, 1 | parents across clients (portals) |
| `xdg_system_bell_v1` | 1 | counted; reported to the WM |
| `wp_security_context_manager_v1` | 1 | privileged (no nesting) |
| `ext_session_lock_manager_v1` | 1 | only the launcher's lock program with `--launcher-fd`, else unsandboxed clients (see The session lock) |
| `limen_window_manager_v1`, `limen_material_manager_v1`, `ext_background_effect_manager_v1` | 1, 1, 1 | see Window management and Materials |

- **Scale.** Clients get the scale through `wp_fractional_scale_v1` (in 120ths) and, as an integer rounded up, through `preferred_buffer_scale` and `wl_output.scale`; they get it when the surface is made, before their first buffer, and again when it changes (`--scale`, `[[output]] scale` live, the surface moving to an output of another scale). A surface on several outputs is asked for the highest of their scales (see Outputs).
- **Hit testing.** Input regions decide which surface gets the pointer and touch; the topmost surface whose region contains the point wins, so subsurfaces without input and transparent shadows let input through.
- **Cursor** (`src/cursor.rs`). The cursor is the frame's last quad, over everything: the client's cursor surface (hotspot at the pointer), or a named shape from the xcursor theme (`XCURSOR_THEME`/`XCURSOR_SIZE`, else `[cursor]`), the image nearest to size × output scale, drawn at size × scale pixels; a built-in arrow if the theme has nothing. Over no surface the shape is the default arrow. The DRM backend always draws it, the headless one with `--draw-cursor` (so pictures of other tests stay as they were). Animated cursors show their first frame.
- **Popups** (`protocol/popup.rs`). smithay's positioner logic places a popup against a constraint rectangle relative to its parent: the usable area for popups of windows, the whole output for popups of layer surfaces and of the window manager's surfaces. `xdg_popup.grab` takes smithay's popup grab (keyboard to the topmost popup, pointer kept within the client, a press elsewhere dismisses the chain); a grab whose serial is not one of the latest presses delivered to the popup's own client is refused with `popup_done`, and so is every grab while the session is locked. When a client closes its grabbing popup itself, the motion the ended grab swallows is sent again, so the next click reaches the window.
- **Selections** (`protocol/selection.rs`). The selections follow keyboard focus. smithay notices a dead source only when it sends the selection again, so after any client disconnects limen moves the selection focus away and back: the focused client and clipboard managers hear at once that the selection is gone. The drag icon is drawn at the pointer (moved by its `wl_surface.offset`) until the drop. smithay sends no `target` event to a drag source on `accept`.
- **Pointer** (`protocol/pointer_ext.rs`). Mice and touchpads send relative motion (`InputEvent::PointerRelative`; the DRM backend passes libinput's accelerated and raw deltas): the client under the pointer gets `relative_motion`, then the pointer moves unless a lock holds it still or a confinement keeps it in its region. A constraint activates when its surface has the pointer inside the region; a lock's position hint moves the pointer when the lock ends. Gestures and touch go through smithay's pointer and touch handles.
- **Input methods** (`protocol/keyboard_ext.rs`). smithay connects the focused client's text input with the input method (fcitx5 works: activation, keyboard grab, keys forwarded through its virtual keyboard, commit strings); candidate popups are tracked as popups of the focused window. A shortcut inhibitor makes the window manager's bindings reach the client while it has focus.
- **Privilege** (`protocol/security.rs`). `is_restricted(client)` is true for clients that connected through a `wp_security_context_v1` listener (Flatpak). The session lock manager, layer-shell, data control, the input method, the virtual keyboard, output management (`zwlr_output_manager_v1`), the security-context manager and screen capture (image-copy-capture, both capture source managers, wlr-screencopy, the foreign toplevel list) filter on it: a sandboxed client does not see those globals at all. A client with no client data (one limen did not accept itself) counts as restricted. The window manager's global is visible only on its own socket.
- **What a sandboxed client sees.** Every global, and whether a client of a security context sees it:

  | Global | Sandboxed? | Why |
  |---|---|---|
  | `wl_compositor`, `wl_subcompositor`, `wl_shm`, `zwp_linux_dmabuf_v1`, `wp_linux_drm_syncobj_manager_v1`, `wp_viewporter`, `wp_fractional_scale_manager_v1`, `wp_single_pixel_buffer_manager_v1`, `wp_alpha_modifier_v1`, `wp_content_type_manager_v1`, `wp_tearing_control_manager_v1`, `wp_presentation` | yes | drawing its own surfaces; nothing of other clients |
  | `wl_output`, `zxdg_output_manager_v1` | yes | the layout, which every client needs to place itself |
  | `wl_seat` | yes | input goes to the focused surface only; grabs need a press delivered to the client itself |
  | `xdg_wm_base`, `zxdg_decoration_manager_v1`, `xdg_wm_dialog_v1`, `xdg_toplevel_icon_manager_v1`, `zxdg_exporter_v2`/`zxdg_importer_v2`, `xdg_system_bell_v1` | yes | windows; their stacking is the window manager's, below top and overlay layers |
  | `xdg_activation_v1` | yes | a token is accepted only from the client with keyboard focus; the window manager decides |
  | `wp_cursor_shape_manager_v1` | yes | its own cursor, only over its own surfaces |
  | `wl_data_device_manager`, `zwp_primary_selection_device_manager_v1` | yes | selections follow keyboard focus; drags need its own press |
  | `zwp_pointer_constraints_v1`, `zwp_relative_pointer_manager_v1`, `zwp_pointer_gestures_v1` | yes | only while its surface has the pointer (games) |
  | `zwp_text_input_manager_v3` | yes | text input into its own surfaces |
  | `zwp_keyboard_shortcuts_inhibit_manager_v1` | seen, never active | an inhibitor of a sandboxed client is never activated: it could take every binding of the window manager away; the global stays so that programs asking for it do not fail |
  | `zwp_idle_inhibit_manager_v1` | yes | counts only while its surface is drawn |
  | `ext_idle_notifier_v1` | yes | a presence signal only; chat programs use it for "away" |
  | `limen_material_manager_v1`, `ext_background_effect_manager_v1` | yes | glass under its own surfaces |
  | `zwlr_layer_shell_v1` | **no** | top and overlay surfaces cover every window and can take the keyboard (exclusive interactivity): keystroke capture and fake system dialogs |
  | `ext_session_lock_manager_v1` | **no** | see The session lock |
  | `zwlr_data_control_manager_v1`, `ext_data_control_manager_v1` | **no** | every clipboard |
  | `zwp_input_method_manager_v2`, `zwp_virtual_keyboard_manager_v1` | **no** | read and type into every window |
  | `ext_image_copy_capture_manager_v1`, both capture source managers, `zwlr_screencopy_manager_v1`, `ext_foreign_toplevel_list_v1` | **no** | screen capture and the list of every window |
  | `zwlr_output_manager_v1` | **no** | changes the outputs |
  | `wp_security_context_manager_v1` | **no** | no nesting |
  | `limen_window_manager_v1` | **no** | the window manager only (see Window management) |

  Nothing a sandboxed client can make is drawn or hit above a top or overlay layer surface: windows (also full screen) and their popups are below those layers in every frame, and while locked only lock surfaces are drawn.
- **While locked.** Only the lock gets input or is drawn (`scene::lock`); the client protocols add: no selection is offered to the lock client (selection focus is nobody), a selection set during the lock (only the lock client can) is cleared at once, no drag icon is drawn, shortcut inhibitors are inactive and pointer constraints released (smithay on pointer leave; none activates while locked), the lock surface's text inputs get no focus (no input method is activated for it, nothing committed into it; conservatively, also an on-screen keyboard), an input method's keyboard grab is not granted (and one held from before is ended, as every grab is), keys of virtual keyboards are dropped, and a cursor surface is drawn only if it belongs to the client with pointer focus (the lock), else the default arrow. smithay calls `focus_changed` only for a new keyboard focus, so an unset focus reaches these hooks after the dispatch.
- **Limits** (`protocol/limits.rs`; security review). Nothing a client does ends limen: a listening socket whose `accept` fails (`EMFILE`, `ENFILE`) pauses and is enabled again after 250 ms, with the connections waiting in the kernel's backlog (smithay's security-context listener, which returns its errors to the event loop, is wrapped the same way); the display's dispatch logs its errors. The soft `RLIMIT_NOFILE` is raised to the hard limit at start (xwayland-satellite gets the original back). One process (`SO_PEERCRED`) gets at most 32 live connections, all clients together 1024; a connection over a limit is closed at once; the launcher's clients are not counted. A client's shm pools and shm buffers (each pool holds a descriptor in limen, also while a buffer of a destroyed pool lives) are limited to 1024; over that it gets a protocol error. At most 256 security contexts exist at a time. limen stopped while the session is locked exits with status 3 (`EXIT_WHILE_LOCKED`), so that the launcher can end the login session instead of leaving a console behind (see [lock-security.md](lock-security.md)).
- **Fallback focus.** Under `--fallback-placement` without a window manager, the newest window has keyboard focus and a press focuses a window, so programs can be typed into.
- **X11** (`src/xwayland.rs`). `--xwayland` (unless `limen.toml` says `[xwayland] enabled = false`) starts `xwayland-satellite` (`[xwayland] command`; it must take `-listenfd`, as 0.8.3 does) on the first display whose sockets limen can make itself, with `WAYLAND_DISPLAY` set to limen's socket and the listening socket as `-listenfd FD`, and prints `DISPLAY=:N` after its other start-up lines. limen makes and holds the display's lock file `/tmp/.XN-lock` (exclusively), the abstract socket `@/tmp/.X11-unix/XN` (bound, never listening: no other user can bind it, and X clients, which try it first, fall back to the path) and the path socket `/tmp/.X11-unix/XN` (mode 0700 before it listens: only the user connects); a display where any of them exists is skipped (another user who held the abstract name received the session's X clients, and the satellite's own path socket was world-connectable). They go when limen stops. If it exits it is started again on the same display, up to five times in a row within ten seconds each, with growing delays; it stops with limen, and dies with it through `PR_SET_PDEATHSIG` if limen is killed. X windows reach limen as ordinary Wayland toplevels of the satellite, so they are managed, drawn, captured and restricted like any other client's; limen has no `xwayland_shell` and no X window manager. The session launcher (`victi-session`) passes `--xwayland` and hands limen's `DISPLAY` to the session's parts; it starts no satellite of its own.
- **Settings** (`src/config.rs`): `limen.toml` from `$XDG_CONFIG_HOME/victi` (`--config-dir`, `--no-config`), watched; see the table in `config.rs` for what applies live (keymap and repeat, libinput settings, cursor, output scale, default motion, the largest blur) and what at start (DRM mode, software rendering, Num Lock, xwayland). Command-line flags win, also after a reload.

## Tests

- Scenario tests run `limen` headless inside the test process (each with its own runtime directory and sockets under `/tmp/victi-test-limen-*`, so they run in parallel) and start the stub client, and later `metator`, as child processes. A test window manager (`tests/support/wm.rs`) runs on the test thread and is pumped after every turn of the compositor's loop, so a test decides when it answers. Tests check geometry from the scene, what clients and the window manager were told, and pictures, against references with a tolerance. Pictures go to `target/scenarios/`.
- The headless backend has a manual clock (`Options::manual_clock`): motion time moves only with `Limen::advance_clock`, so a test steps an animation frame by frame and gets the same positions every run. `Options::record_frames` keeps every rendered frame's node boxes. Input is injected with `backend::TestInput` (keys and buttons by Linux code, pointer positions).
- Rendering uses a software Vulkan adapter (lavapipe) by default, a device per compositor; `LIMEN_TEST_GPU=hardware` runs on the GPU, with one device shared by all compositors of a test process (`Options::gpu`): one device per compositor deadlocks in the NVIDIA driver when one is destroyed while others are in use. A test that needs a device independent of the compositors' (a client's driver, a reader of exported dmabufs) takes the process's second shared device (`harness::second_gpu`); no test opens or destroys a device of its own on the GPU. Shared devices wait up to 60 s for video memory that other processes hold and then fail with `OUT OF VIDEO MEMORY` (`tests/support/vram.rs`). `LIMEN_UPDATE_REFERENCES=1` rewrites `tests/references/`.
- A watchdog (`tests/support/watchdog.rs`) fails a test process that makes no progress for 90 s (`LIMEN_TEST_WATCHDOG`): it prints what each test was doing and every thread's backtrace, then kills the process, so a call that never returns cannot hang the run. Every GPU target (`scenarios`, `materials`, `dmabuf`, `nested`, `lock`, `capture`, `clients`) is watched and checks that its watchdog fires.
- The harness stops the stub clients and lets the compositor see them go before it drops a compositor. Without that, the surfaces of clients still connected were never destroyed (smithay's object data reference each other; the destructors that run on a disconnect break that) and their textures kept the wgpu device alive: on NVIDIA every Vulkan device holds about 200 MB of video memory, so a test process leaked that much per test until device creation failed with out-of-memory (with the shared device, the textures would pile up in its memory instead).
- The `dmabuf` test target needs a GPU; on lavapipe it checks that no dmabuf global exists and every other test says why it is skipped. On a GPU: the global and its feedback against what the device reports; windows from dmabufs (stub client `--dmabuf`, allocated and filled with Vulkan) against the same windows from shm, byte for byte, for every format; failed imports (a modifier not offered, a memfd, a wrong plane count, `create_immed`); a buffer destroyed while shown; a swapchain of two buffers redrawn a hundred times (imported once each, every commit shown, every replaced buffer released, nothing piling up); `Y_INVERT`; explicit sync with real DRM timelines; and a real client: scaena drawing the bar of victi-shell, which allocates its own dmabufs (`LIMEN_SCAENA`, `LIMEN_SCENES`). Its tests take turns on the GPU (each uses the two shared devices and may start a stub client with a device of its own). The `materials` target draws the stripes and the panels scenes with every buffer a dmabuf and compares them with shm.
- The `materials` test target drives `limen_materials_v1` and `ext-background-effect-v1` from a client inside the test (requests, then the compositor's loop, then a `wl_display.sync`), and checks the glass over a test backdrop of black and white stripes and colour blocks: blur in linear light and close to the requested Gaussian, untouched pixels outside, rounded corners, tint, refraction near the edge only, high contrast without a capture, glass following what moves behind it, and no frame for an unchanged scene. Its `wm` tests do the same with the test window manager, which gives its own surfaces glass: a glass bar over a window moving with a spring (stepped with the manual clock), a glass frame decoration following its window, node opacity, clip, box fitting, scale and hide/show applied to glass, glass on glass between a top layer and a decoration, and region changes held together with a held buffer. Showcase pictures for people go to `target/showcase/` (`glass.png`: panels of every material; `desktop.png`: a glass bar over two windows placed by a window manager, one with a glass frame); the ignored `bench` test measures frame cost.
- Tests drive the `limen` binary itself (arguments, SIGTERM, the screenshot on exit, the debug socket).
- The `clients` target drives the client protocols from Wayland clients inside the test (`tests/clients/client.rs`, a general client that logs every event as a line): viewport crop and scale, buffer scale and transforms, fractional scale drawn pixel for pixel, input regions, opaque regions, single-pixel buffers, alpha modifier, content type and tearing hints, subsurface sync and desync; cursor shapes from the theme, client cursor surfaces, the cursor at scale 2; popup constraints against a bar's exclusive zone, grabs with nested popups and dismissal, a refused grab, reposition, popups of layer surfaces; layer-shell arrangement (a bar created or recreated after the others still pushes them down and reconfigures them, unmapped surfaces reserve nothing, zone -1, stacking of zones on one edge); clipboard between two clients and the source dying, primary selection, drag and drop with an icon, pointer lock and confinement with relative motion, gestures, touch, an input method committing text, a virtual keyboard, shortcut inhibition under the test window manager; the seat extensions while the session is locked; attacks on the lock from the security review (`lock_attack.rs`: popup grabs with stale, guessed and foreign serials, a drag, an input method, keys after the lock program died, who may lock and take over, a touch held across the lock; every key of every client checked); dialogs, toplevel icons, xdg-foreign, the bell, a security context hiding privileged globals; xwayland-satellite (with a stand-in program); and the settings, at start and live.
- The `nested` target also locks a nested limen with an in-test lock client: `locked` only after the host has drawn a locked frame, no host frame from then until the unlock and no nested frame made while locked (recorded through the debug socket's `record-frames`) shows a session pixel; and a lock started while the host hides the window: no `locked` while hidden, and the first host frame showing the window again shows the lock.
- The `nested` target runs `limen --backend nested` inside a headless limen in the test process (with test window managers on both): the host's frame shows the nested frame pixel for pixel (Vulkan WSI and the shm fallback), a resize is a new output mode, host input reaches a client inside, the grab key, stopping when the window is closed or the host dies, and frame pacing (nothing drawn while idle or hidden, never faster than the host). An ignored test runs the grab under niri. See [nested.md](nested.md).
- The debug socket (`src/debug.rs`, `--debug-socket NAME`) is how scenarios outside the process look at limen: `state` returns the scene as JSON (node boxes as drawn, targets, focus, layers, usable area, whether everything has settled), `screenshot` and `dump` write the last frame as PNG, `key`, `pointer` and `button` inject input through the same path as a device. `victi-session/tests/scenarios` runs the whole session on it.
- The `scanout` scenarios prove the DRM backend's GPU side without a display: the headless scene drawn again into exported scan-out images (8 and 10 bits, red/blue swapped too) and into GBM images, read back by importing the dmabuf into a second Vulkan device, equals the headless frame; frames round a swapchain with ownership transfers; a sync file from a wgpu submission signals, and covers its own frame while other threads submit to the device; the dmabuf imports into the DRM driver, and becomes a framebuffer where the card node may be opened. `--backend drm` itself is never started by a test (from a console login it would take the screen).
- The `lock` test target drives `ext-session-lock-v1` from a lock client inside the test (`tests/lock/client.rs`) over a session of stub-client surfaces: a red window with a yellow popup, a green glass bar on the top layer, a magenta panel on the overlay layer, all colours with red or green in them, while the lock's are black and blue. Every frame rendered during a test is read back (`Limen::record_lock_frames`) and every frame made while locked is checked for session pixels. Scenarios: black before the lock surface has a buffer, `locked` only after a locked frame, the lock surface (translucent, with glass) over black, hit testing and unlock; input to the lock only (keys, a window manager's binding, the pointer, the pointer position and the window under the pointer the window manager hears) and `session_locked`/`session_unlocked`; the lock client dying (black, keys go nowhere, a new client takes over and unlocks); a second lock refused, its unlock and an unlock before `locked` refused; the output unplugged and a bigger one plugged in while locked (headless `headless_unplug`/`headless_plug`); a lock with no output confirmed at once; idle notification and inhibitors. `victi-shell/lock/tests/e2e.rs` runs the real lock program under the `limen` binary.
- The `capture` target: outputs and windows captured into shm (and into dmabufs on a GPU) against the screenshot, damage, cursor modes, clients going away, many sessions, constraints, the locked policy, and grim (see [capture.md](capture.md)).
- Several outputs (`tests/scenarios/outputs.rs`, with reference pictures per output in `tests/references/outputs-*.png`): the layout and what the window manager and the debug state say of it; a window across the seam between outputs of scale 1 and 1.5; glass across a seam equal to one output twice as wide; a rotated output's pixel orientation under all eight transforms; outputs plugged in and out with clients alive (a layer surface on a removed output closed, windows and clients kept, the pointer moved into the layout); the pointer and the cursor crossing outputs of different sizes and scales; frames only on the output that changed; motion paced by each output's own refresh; `[[output]]` settings applied live. `tests/clients/outputs.rs`: `enter`/`leave` and the preferred scale as a window moves, `xdg-output`, globals coming and going, fullscreen on a chosen output, popups kept on their output; `tests/clients/output_management.rs`: the protocol from a client and `wlr-randr` (`LIMEN_WLR_RANDR`, else the PATH); `tests/clients/layer.rs`: layer surfaces arranged per output. The `lock` and `capture` targets have two-output tests too.
- The `robust` target (`tests/robust`) is limen against misbehaving clients: a fuzzer that speaks the wire protocol over a raw socket (requests made from a table of the protocol XML, with arguments that suit their names and motifs that reach deep state), the same against the window manager's socket, malformed wire data, the per-client limits of [limits.md](limits.md), and a regression test for each finding. Its oracles: no panic (the guard counts every one), no turn of the loop beyond a bound, only errors the protocols define, an innocent window's pixels and answers unchanged, and nothing of a client held after it went (clients, scene nodes, captures, retired buffers, the renderer's GPU objects, the client's memfds). Fixed seeds by default; `LIMEN_FUZZ_SECONDS=600` fuzzes for that long.
- Hardware-only checks (direct scanout, VRR, sleep, hot-plug) are run by hand on a test machine.

## First milestone

DRM backend on NVIDIA, shm and dmabuf import, the compose and present passes, one output, keyboard and pointer, `xdg-shell`, `layer-shell`, a minimal `limen_window_management_v1`, one material (blur with rounding and tint), the headless backend and one scenario test.

Done so far: the headless backend, shm and dmabuf import (with explicit sync), compose and present, `xdg-shell`, `layer-shell`, `limen_window_management_v1` with motion, input from tests, materials (`limen_materials_v1`, `ext-background-effect-v1`, the backdrop and material passes), the DRM backend with libinput (its GPU side proven on NVIDIA without a display, see [drm.md](drm.md)), screen capture (not part of the milestone, see [capture.md](capture.md)), the nested backend (limen as a window in another Wayland compositor, see [nested.md](nested.md)). Left: the first run on the display.

## Open

- One thread, or a render thread per output.
- Whether to implement smithay's renderer traits on top of the wgpu renderer to reuse its helpers, or stay fully separate. For now separate: the protocol side already gets what it needs without them (`on_commit_buffer_handler` keeps buffers, damage and the surface view; `desktop::Window` and `PopupManager` give geometry, popups, frame callbacks and presentation feedback). The traits would buy smithay's damage tracker and element rendering, which assume one texture per surface drawn straight to the output, not a linear working image with passes and materials. Revisit if direct scanout or screencopy helpers turn out to need them.
- Vulkan- or GBM-allocated scan-out images by default on NVIDIA: Vulkan now, GBM as the fallback; the first run on the display decides (see [drm.md](drm.md)).
- Direct scanout: in which milestone. Explicit sync is there (see Client buffers); its GPU-side waits are not.
- Per-surface dmabuf feedback: a scan-out tranche for a fullscreen surface once direct scanout exists (`DmabufHandler::new_surface_feedback`, `SurfaceDmabufFeedbackState`).
- Node opacity is multiplied into each surface of the node (and each region of its glass), so overlapping surfaces of one node (a decoration under a translucent window) fade unlike a flattened picture would: a fading window over its glass frame lets the frame show through where the flattened node would not. Drawing a node into its own image first would fix that at the cost of one image per fading node; its glass would then be drawn into that image from a capture of what is behind the node.
