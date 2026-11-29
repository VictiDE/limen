# Limits on what a client can make limen hold

A compositor holds things for its clients: surfaces and their state, shm pools (an fd and a mapping each), buffers, regions, callbacks, capture sessions with images on the GPU, tokens, icons. Without a bound, one client can grow any of them until the compositor runs out of memory, file descriptors or GPU memory, and every other client goes down with it. `src/protocol/limits.rs` counts what a client holds where that matters (in the client's own data, so the counts go with it) and limits it.

Where the protocol has no way to refuse, a client that goes beyond a limit is disconnected with `wl_display.no_memory` ("the compositor will not hold more"; the message names the limit). Where it has one, that is used instead.

| What | Limit | Beyond it |
|---|---|---|
| `wl_surface`s per client | 4096 | `wl_display.no_memory` |
| `wl_shm_pool`s per client | 1024 | `wl_display.no_memory` |
| shm `wl_buffer`s per client | 8192 | `wl_display.no_memory` |
| rectangles added to or subtracted from one `wl_region` | 4096 | `wl_display.no_memory` |
| frame callbacks of one surface before a commit | 256 | `wl_display.no_memory` |
| damage rectangles of one surface before a commit | 256 | the whole buffer counts as damaged (no error) |
| idle inhibitors per client | 256 | `wl_display.no_memory` |
| activation tokens per client not used yet | 64; unused ones are forgotten after 10 s | the token is not kept (using it later activates nothing, as an unknown token) |
| screen capture sessions per client (`ext-image-copy-capture`) | 64 live | the new session is `stopped` at once |
| `wlr-screencopy` frames per client not copied yet | 64 | the new frame `failed` |
| toplevel icon image side | 1024 px | the image is ignored (not copied) |
| images per toplevel icon | 16 | further images are ignored |
| virtual keyboard keymap | 1 MiB | the keymap is ignored (as smithay ignores invalid ones) |
| popup nesting | 64 popups deep | `xdg_wm_base.invalid_popup_parent` |
| subsurface nesting | 32 levels | `wl_display.no_memory` |
| configures a toplevel leaves unacked | 64 | requests that ask for one (maximize, fullscreen and their opposites) get none |
| events queued for the window manager during an update (bells, move, maximize, bindings) | 4096 | further ones are dropped |

Numbers from clients are clamped where smithay or limen do arithmetic with them: rectangles of regions and damage, positioner rectangles, offsets and sizes, window geometry, size limits, layer-surface sizes and margins, the cursor hotspot stay within 2^24 of the origin (`protocol::compositor::COORDINATE_LIMIT`); a negative region or damage size is an empty rectangle.

## Bounded without a counter

- **Strings** (titles, app ids, tags, mime types, tokens, names): a message is at most 4 KiB on the wire, and each of these replaces the previous one.
- **Selections**: limen never reads or buffers a selection's data; the fd goes from the receiving client to the source client, so data in transit is between them.
- **The window manager's holds** keep a client's commit until the update that reported it ends or its timeout (300 ms by default, at most four times that), also when the client has gone.
- **The guard** (`src/guard.rs`): a panic while handling a client's requests disconnects that client with `wl_display.implementation` instead of ending the session.

## File descriptors

`limen` raises its soft limit of open files to the hard one at start (`lib.rs`, `raise_fd_limit`): with the usual soft limit of 1024 a single client holding a few hundred pools would leave none for other clients (accepting them fails; the listening socket then waits instead of ending the event loop) and the GPU driver. The pool and buffer limits keep one client far below the hard limit. Programs limen starts (xwayland-satellite) inherit the raised limit.

## Not limited (yet)

- **dmabuf buffers**: each import holds the client's dmabuf fds (1–4) and a `VkImage` on the client's own memory. They are not counted per client; the raised fd limit is the bound.
- **Commits waiting for an acquire point** (explicit sync) or a dmabuf's fences: smithay queues every later commit of the client behind them. A client that never signals its point and keeps committing grows that queue.
- **Objects in general**: wayland-rs keeps every object a client creates; only the ones above are counted. A client can create many `wl_callback`s with `wl_display.sync` (each is answered and destroyed in the same dispatch) or other cheap objects.
- **smithay's per-surface configure queue** beyond the client's own requests: a toplevel that never acks keeps every configure the window manager's changes send.
