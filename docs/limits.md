# Limits on what a client can make limen hold

`src/protocol/limits.rs` holds the caps: those a security review asked for (connections, shm objects, security contexts, descriptors, listeners that pause instead of failing) and the robustness tests' (`MAX_*`), in one place. A compositor holds things for its clients: surfaces and their state, shm pools (an fd and a mapping each), buffers, regions, callbacks, capture sessions with images on the GPU, tokens, icons. Without a bound, one client can grow any of them until the compositor runs out of memory, file descriptors or GPU memory, and every other client goes down with it. What a client holds is counted where that matters, in the client's own data (`ClientCounts`), so the counts go with it.

Where the protocol has no way to refuse, a client that goes beyond a limit is disconnected with `wl_display.no_memory` ("the compositor will not hold more"; the message names the limit). Where it has one, that is used instead.

| What | Limit | Beyond it |
|---|---|---|
| live connections of one process | 32 (`CONNECTIONS_PER_PROCESS`; the launcher's clients not counted) | the connection is closed at once |
| live connections in all | 1024 (`CONNECTIONS`) | the connection is closed at once |
| live shm pools and shm buffers of one client, together | 1024 (`SHM_OBJECTS_PER_CLIENT`; each holds the pool's fd and mapping) | `wl_shm.invalid_fd` on the object that went over |
| live security contexts in all | 256 (`SECURITY_CONTEXTS`) | the new one is not listened on |
| `wl_surface`s per client | 4096 | `wl_display.no_memory` |
| rectangles added to or subtracted from one `wl_region` | 4096 | `wl_display.no_memory` |
| frame callbacks of one surface before a commit | 256 | `wl_display.no_memory` |
| committed frame callbacks no frame answers (the surface not shown: hidden, behind the lock, on no output, without a role) | answered about a second after their commit (`protocol::frame_callbacks`, between 1 and 1.25 s) | (`done`) |
| damage rectangles of one surface before a commit | 256 | the whole buffer counts as damaged (no error) |
| subsurface nesting | 32 levels | `wl_display.no_memory` |
| idle inhibitors per client | 256 | `wl_display.no_memory` |
| activation tokens per client not used yet | 64; unused ones are forgotten after 10 s, and with their client or surface | the token is not kept (using it later activates nothing, as an unknown token) |
| screen capture sessions per client (`ext-image-copy-capture`) | 64 live | the new session is `stopped` at once |
| `wlr-screencopy` frames per client not copied yet | 64 | the new frame `failed` |
| a window capture's size | 16384 per side (`capture::MAX_CAPTURE_EDGE`) | the capture is cut there |
| toplevel icon image side | 512 px (`shell_ext::ICON_MAX_EDGE`) | `xdg_toplevel_icon_v1.invalid_buffer` |
| images per toplevel icon | 16 (`ICON_MAX_IMAGES`) | further images are ignored |
| virtual keyboard keymap | 1 MiB, and no larger than its file | `zwp_virtual_keyboard_v1.no_keymap` |
| a gamma table (`wlr-gamma-control`) | exactly `3 × gamma_size` `u16`s (`gamma_size` at most 65536, `output::gamma::MAX_SIZE`: 384 KiB), a regular file read with `pread`, never mapped | another size: `zwlr_gamma_control_v1.invalid_gamma`; not a regular file or unreadable: `failed` |
| popup nesting | 64 popups deep | `xdg_wm_base.invalid_popup_parent` |
| configures a toplevel leaves unacked | 64 | requests that ask for one (maximize, fullscreen and their opposites) get none |
| events queued for the window manager during an update (bells, move, maximize, bindings) | 4096 | further ones are dropped |
| an output's position (wlr-output-management) | 2^20 from the origin | the configuration `failed`s |
| events not yet written to a connection of the window manager's process (its socket full) | 4 MiB (`wm::WM_BUFFER_SIZE`; other clients: wayland-backend's 4 KiB) | the connection is closed |
| one update of a window manager that keeps showing signs of life (requests, CPU time) | 6 times the unresponsive timeout (`wm::UNRESPONSIVE_CAP`; 10 s without a sign of life) | `unresponsive` |
| a motion towards one target | 10 s (`motion::target::MAX_MOTION`); 30 frames in a row that show no change, on every output that presents (`motion::unseen::UNSEEN_FRAMES`) | it ends on its target |
| live dmabuf `wl_buffer`s per client | 256 (`MAX_DMABUFS`; each holds the client's dmabuf fds and a `VkImage` on its memory; some drivers allow only 4096 memory objects per device) | `create` answers `failed`; `create_immed` gets `invalid_wl_buffer` (smithay's) |
| commits queued behind a buffer that is not ready (an explicit-sync acquire point or a dmabuf's fences not signalled), per client | 128 (`MAX_HELD_COMMITS`; smithay keeps every later commit of such a surface, with its state and buffer, until the wait ends; at most 8 of them wait with an fd of their own, `dmabuf::MAX_WAITS`) | `wl_display.no_memory` |
| objects of any kind per client | 65536 (`MAX_OBJECTS`), counted every 4096 requests of the client (`OBJECT_COUNT_EVERY`; a count walks them all), so a client may be up to that many past it before it is noticed | `wl_display.no_memory` |

Numbers from clients are clamped where smithay or limen do arithmetic with them: rectangles of regions and damage, positioner rectangles, offsets and sizes, window geometry, size limits, layer-surface sizes and margins, the cursor hotspot stay within 2^24 of the origin (`protocol::compositor::COORDINATE_LIMIT`); a negative region or damage size is an empty rectangle.

## Bounded without a counter

- **Frame callbacks and registries**, which a client cannot destroy itself (neither interface has a destructor request): every `wl_callback` of `wl_surface.frame` is known to limen until it is destroyed (`protocol::frame_callbacks`). The frames answer those of the surfaces they show; a surface that goes answers all it still holds with `done` (committed, never committed, in commits held behind a blocker), and committed ones nothing answers are answered about a second after their commit, so a surface that is never shown and keeps committing holds at most a second's worth. Before, smithay dropped a destroyed surface's callbacks unanswered: each stayed in the client's object map and in limen for the life of the connection (seen with a bar on a monitor unplugged while a callback was outstanding, about one cycle in five). Callbacks of commits held behind a buffer that never becomes ready stay while their surface lives (`MAX_HELD_COMMITS` bounds them). A `wl_registry` is destroyed with `wl_fixes.destroy_registry` (`protocol::fixes`); a client that does not use it keeps its registries for the connection's life, as before (Mesa's Vulkan WSI makes one per query and destroys it when `wl_fixes` is offered).

- **Strings** (titles, app ids, tags, mime types, tokens, names): a message is at most 4 KiB on the wire, and each of these replaces the previous one.
- **Selections**: limen never reads or buffers a selection's data; the fd goes from the receiving client to the source client, so data in transit is between them.
- **The window manager's holds** keep a client's commit until the update that reported it ends or its timeout (300 ms by default, at most four times that); a commit of a client that has gone is dropped, not applied.
- **The guard** (`src/guard.rs`): a panic while handling a client's requests disconnects that client with `wl_display.implementation` instead of ending the session.

## File descriptors

`limen` raises its soft limit of open files to the hard one at start (`limits::raise_fd_limit`) and gives programs it starts the original one back. An `accept` that fails (`EMFILE`, `ENFILE`) on any listening socket (the main one, the window manager's, a security context's) pauses that listener for 250 ms instead of ending the event loop; the connections wait in the kernel's backlog. The timer that enables it again is armed only while a listener is paused, and goes once it has (it re-armed itself every 250 ms for the life of limen before: four wake-ups a second on an idle desktop; `tests/perf/idle.rs` allows a few in ten seconds at rest). The shm and connection limits keep one client far below the hard limit. A security context's listen fd that is no listening Unix stream socket is `invalid_listen_fd`.

## Work that grows with what a client holds

A limit bounds memory; the time one turn of the loop takes needs more. smithay keeps every surface of every client in one list and removes a destroyed surface by walking it (`CompositorState::surfaces.retain`), so a client with thousands of surfaces going away costs its surfaces times the surfaces there are (`robust::limits::a_client_at_the_surface_limit_goes_in_a_bounded_turn`, 4080 surfaces: about 15 ms in a release build, 0.2 to 0.7 s in the test suite's debug build, on the test machine, lavapipe or the RTX 4060 alike: CPU work); `MAX_SURFACES` bounds it for one client, but the list holds every client's surfaces, so many clients near the limit (one process may have 32 connections) make one of them going cost more. limen cannot avoid it without changing smithay: `retain` walks the whole list whatever the order surfaces are destroyed in (there is no fast path to hit), and wayland-backend destroys a dead client's objects in one batch when it reads the hang-up, so spreading the teardown over several turns would mean destroying the client's surfaces itself first (`Handle::destroy_object`) and getting their destructors run, which wayland-backend does only as a side effect of dispatching a client. The fix belongs in smithay (the list indexed, or searched from the end and `swap_remove`d). The robustness suite's window-manager fuzzer saw its slowest turns there: a window manager disconnected while it held about 3000 surfaces (0.2 to 0.5 s). limen's fallback placement (`--fallback-placement`, tests and the greeter's kiosk) arranged every window again for each window created or destroyed, and each arrangement looked every window up in a list: a client going away with a thousand windows froze the loop for five seconds. The arrangement is now made once at the end of the dispatch (a new window gets its own place just before its initial configure, the others theirs at the end), which takes such a turn to well under a second (`robust::limits::a_thousand_windows_come_and_go_in_bounded_turns`).

## Outputs plugged in and out

Nothing of an unplugged output stays in limen but its registry name's placeholder (`protocol::output`): a jemalloc heap profile of limen with every allocation sampled, 50 outputs plugged in and out with nothing connected, kept 4560 bytes more, about 90 bytes an output, the growth of the registry's table. `tests/robust/outputs.rs` checks the rest: no entry of limen names an unplugged output (`Limen::output_residue`), the `Output` is dropped although a client still holds its `wl_output`, `zxdg_output_v1` and finished heads, and the renderer's GPU objects do not grow. Before, the capture damage history of every output stayed (by name), a window manager that did not destroy a removed `limen_output_v1` kept the `Output` alive, and so did a finished `zwlr_output_head_v1` (or mode) a client kept, which a client of version 1 or 2 cannot release.

What the soak's `output-cycle` loop showed beyond that (`victi-soak loop output-cycle`, lavapipe, 2026-11-30) is not limen's: its resident memory climbs while outputs of new sizes appear (wgpu's and the Vulkan driver's pools of command buffers and staging memory grow to the largest frame seen, the allocators keep what they had) and then stays (no growth from cycle 100 to 200 of a 200-cycle run, as in the RTX 4060 runs, where it fell back); and scaena's shell host (`victi-host`) never destroys what it bound for a bar that went: per output plugged in about 45 `wl_registry`, 50 `wl_shm`, 4 `wl_compositor` and `wl_data_device_manager`, 2 `wl_output` and `zxdg_output_v1` objects more, which limen must keep while the client lives (with its threads and file descriptors growing on scaena's side). At that pace the host reaches `MAX_OBJECTS` after some 600 outputs and is disconnected. limen offers `wl_fixes` now, so the host can destroy the registries it made (wayland-client's `GlobalList::destroy`); the other objects are its own to destroy. xwayland-satellite keeps one `wl_output` of every output that went. The soak's other leak was limen's: a bar that had a frame callback outstanding when its monitor went (about one cycle in five) destroyed its surface on `closed`, and smithay dropped the callback without `done`, so it stayed in the host and in limen; a surface that goes now answers all its callbacks (`tests/robust/callbacks.rs`), and `state`'s `clients` counts what each client holds.

## Counting what a client holds

The debug socket's `state` has `clients`: every client with its live objects, in all (`objects`) and for the ten interfaces with the most (`interfaces`, `[name, count]`), with its pid and role (`wm`, `lock`, `sandboxed`, `client`), counted when asked (a walk over every object of every client: on request only, never per frame; `limits::client_objects` in tests). So a test or the soak tool sees a client's objects grow without parsing `WAYLAND_DEBUG` traces.

## Not limited (yet)

- **smithay's per-surface configure queue** beyond the client's own requests: a toplevel that never acks keeps every configure the window manager's changes send.
