# The session lock, as an attacker sees it

This is the lock re-read after the fixes for the security review of 2026-11-29 (the finding ids below are that review's). It states what limen guarantees while the session is locked, where each guarantee is enforced, which tests prove it, and what the Linux desktop model leaves open. How the lock works is in [architecture.md](architecture.md#the-session-lock).

## Who attacks

As in the report:

| | Attacker | What limen holds against it |
|---|---|---|
| (a) | an unsandboxed process of the same user | everything below that does not need more than the Wayland protocol; not ptrace, `LD_PRELOAD`, `kill` or the user's files (see Residual risks) |
| (b) | a sandboxed client (`wp_security_context_v1`, Flatpak) | everything below |
| (c) | another local user | sockets: the runtime directory is 0700; the X display's sockets are limen's own, 0700; the debug socket only in a private directory, 0600, same-uid peers; screenshots 0600 |
| (d) | a person at the keyboard | the password, through the lock program; limen gives the lock surface nothing else to bypass |

## The invariants

While the session is locked (`scene.lock.is_locked()`: from the moment a lock is granted until a valid unlock, whether or not the lock program is still alive):

### 1. The keyboard: only a lock surface of the lock holder

A key, a `wl_keyboard.enter` or a `modifiers` event reaches a surface only if it is a live lock surface of the lock that holds the session, from that lock's client. With no live holder (the lock program died) no surface may have the keyboard.

- **Choke point.** `Limen::allowed_keyboard_target` (`protocol/lock.rs`), also the filter of the lock surface `update_keyboard_focus` picks while locked (a lock client cut off loses its lock object before its lock surfaces; its window going in between focused one: `regress::a_lock_client_cut_off_with_a_window_hands_the_keyboard_to_no_one`), checked inside the seat's focus type `input::focus::KeyboardFocus`, whose `KeyboardTarget` implementation every enter, key and modifiers event goes through, whatever put the surface there (limen's focus, smithay's popup grab, a grab restoring its root). Debug builds panic on a refusal: one means some path upstream broke the invariant.
- **Grabs.** `Limen::lock_guard_keyboard` ends every keyboard grab (popup, input method) and moves the focus off any other surface when the lock begins, after every dispatch and before every key; `lock_keyboard_clear` checks it again inside the key filter. When the lock begins, keyboard grabs end before pointer grabs (a popup's pointer grab ending would hand the keyboard back to the popup's window).
- **Requests refused while locked:** `xdg_popup.grab`, `zwp_input_method_v2.grab_keyboard`. Keys of virtual keyboards are dropped. No text input is focused, so no input method is activated for the lock.
- **Serials.** Outside the lock too, a request "in response to user input" (`xdg_popup.grab`, `wl_data_device.start_drag`, `xdg_toplevel.move`/`resize`) needs the serial of a press delivered to the asking client itself (`ClientProtocols::is_press_for`): the counter is global, so a guessed, stale or another client's serial is worth nothing. Activation tokens need the creating client to have keyboard focus.
- **Keys typed before the lock surface has a buffer** are kept only for the lock client that holds the session while they are typed, forgotten when it goes or another lock takes over, never given to another client; with no live holder a key is not kept.
- **Bindings.** Only a window-manager binding marked as working at the lock screen triggers, and only one that takes no key the password field needs (below, "Bindings at the lock screen"); with revision 4 of the window-management protocol none can be marked, so none triggers. Shortcut inhibitors are inactive.
- **Tests:** `tests/clients/popup.rs` (`layer_submenus_under_the_lock`: a panel's nested menus grabbing at lock time lose the grab; menus nested on panels made while locked, by a session client and by the lock client itself, grab nothing and draw nothing), `tests/clients/lock_attack.rs` (a popup grab held at lock time; grabs with a stale serial, with 1500 guessed serials around a key typed into the lock, with another client's serial; a drag with the lock's press serial; an input method's grab before and during the lock; keys typed after the lock program died; every test types a password and checks every key event of every client), `tests/lock/main.rs` (`input_goes_only_to_the_lock`, `keys_typed_before_the_lock_surface_shows_reach_it`), `tests/clients/lock.rs`.

### 2. The pointer and touch: only lock surfaces

- **Choke point.** `Scene::surface_under` hit-tests `Scene::visible_surfaces`, which while locked lists only lock surfaces (`scene/lock.rs`): pointer focus and touch go to nothing else. The pointer's surface picked again without motion (`Limen::repick_pointer`, when what is under a still pointer changed) goes through the same hit test.
- When the lock begins pointer grabs end (an implicit click grab, a popup's, a drag), a pointer operation of the window manager ends, and touches held on a session window are cancelled. No drag starts while locked. Pointer constraints release (smithay, on leave) and none activates. The window manager hears neither the pointer position nor the window under it, and starts no pointer operation.
- **Tests:** `input_goes_only_to_the_lock`; `lock_attack::a_drag_needs_a_press_of_its_own_client`, `a_touch_held_across_the_lock_goes_no_further`.

### 3. What is drawn: only lock surfaces, on black, and `locked` only once that is on the screen

- **Choke point.** `Scene::visible_surfaces` (`scene/lock.rs`): only the newest live lock surface of each output and its subsurfaces; compose, glass captures, hit testing, screenshots and frame records all read that list. The background is black. Direct scan-out is off; a client cursor surface is drawn (composed or on the cursor plane alike, `src/cursor_plane.rs`) only if it belongs to the client with pointer focus (the lock), else the theme's arrow; no drag icon. When the lock starts and ends, the renderer forgets its earlier frames (`Backend::forget_frames`).
- **`locked`** is sent only when, for every output, the first frame submitted after the lock began has been presented: the DRM backend counts only page-flip events for this, not its one-second flip watchdog's guesses; the nested backend waits for the host's presentation feedback; an output that shows nothing (unplugged; powered off, once its power-off commit is made: a DPMS off waits for a flip in flight) counts as covered, and its first frame when it is powered on again is drawn from the scene as it is then: a lock frame while locked. A frame submitted before the lock may still be shown before `locked`; none after it shows the session. A failed DRM commit is retried until a frame is shown (`backend/drm/pump.rs`), and an output whose commits keep failing is turned off meanwhile, which counts as covered (its screen is black, not the session's last picture); a cursor-only commit is not a frame.
- **Tests:** `tests/lock/main.rs` reads back every frame rendered during each test and fails on any session pixel in a locked frame (`only_lock_surfaces_are_shown_in_every_frame`, `lock_with_two_outputs`, `output_unplugged_and_plugged_while_locked`); the nested target checks host frames.

### 4. What can be captured: only what is drawn

- **Choke point.** `Limen::capture_policy` is `LockSurfacesOnly`: output captures are the composed frames (the lock only); window captures are black; captures already on the GPU when the lock starts are cancelled before anything is handed out; an output's cursor session hears no pointer position.
- Capture globals are hidden from sandboxed clients.
- **Tests:** `tests/capture/main.rs` (`capture_while_locked_gives_no_session_pixels`, `output_capture_while_locked_shows_only_the_lock`, `output_cursor_sessions_hear_nothing_while_locked`).

### 5. Who can lock, unlock and take over

- **Lock.** `protocol::lock::may_lock`: never a sandboxed client. With a launcher channel (`--launcher-fd`), only the lock program the launcher handed in (role `l`); without one, any unsandboxed client. The global is hidden from everyone else, and `lock()` checks again.
- **Unlock.** Only the current lock, after `locked` was sent; anything else is `invalid_unlock` and changes nothing. A lock that took over may unlock only after a key reached its surface: a client waiting for the lock program to die cannot lock and unlock in one go.
- **Take-over.** The lock client going away leaves the session locked and black; only a client that may lock takes over: in the session, the next lock program the launcher starts.
- **The session around it.** A second lock while the holder lives is refused (`finished`). The window manager's `exit_session` is ignored while locked. Selections are withheld from the lock and one it sets is cleared.
- **Tests:** `lock_attack::only_the_launchers_lock_program_may_lock`, `a_takeover_may_unlock_only_after_a_key`; `shell::security_contexts_hide_privileged_globals`; `tests/lock/main.rs` (`only_the_holding_lock_can_unlock`, `lock_client_dying_keeps_the_session_locked`, `exit_session_is_ignored_while_locked`).

### 6. limen stays up, and says when it stopped while locked

- No client behaviour ends limen: listener errors pause the listener, display errors are logged, the descriptor limit is raised, connections per process and in all, shm objects per client and security contexts are limited (`protocol/limits.rs`). Tests: `cli::running_out_of_descriptors_does_not_stop_limen`, `shell::one_process_gets_a_limited_number_of_connections`, `a_client_gets_a_limited_number_of_shm_objects`.
- limen stopped while locked exits with status 3 (`EXIT_WHILE_LOCKED`), also when a panic unwinds out of the compositor while locked. It cannot hold the VT after it exits: logind gives the VT back to text mode, and a session started from a console login then shows the shell that started it. What the launcher must do about it is below.
- An abort, a signal (`SIGKILL`, `SIGSEGV`) or a GPU fault that kills the process gives no status limen chooses. So the lock state is also written down, outside limen: the state file (`protocol::lock::StateFile`; `--state-file NAME`, by default the socket's path with `.state` appended, announced as `LIMEN_STATE_FILE=` at start) holds one line, `locked` or `unlocked`, written at start and at every lock and unlock as a new file renamed over the old one (mode 0600, only into a directory that is the user's own with mode 0700), and left in place at exit. Whatever way limen ended, `locked` there means a lock began and no unlock followed. Tests: `lock::the_lock_state_is_told_to_the_launcher_and_written_down`, `the_state_file_goes_only_into_a_private_directory`, `a_panic_while_locked_exits_with_3_and_the_state_file_stays_locked` (the binary, locked by a lock client, made to panic by a test hook), `scenarios::launcher::the_binary_exits_with_4_when_its_launcher_is_gone`.
- The launcher channel closing (the launcher is gone, or reading it failed eight times in a row) leaves a session nobody can lock again and no window manager can come to: limen stops with status 4 (`EXIT_LAUNCHER_GONE`). Not while locked: the session stays locked (the lock program may still unlock it), and limen stops with 4 after the unlock. Other read errors pause the channel and it is read again after a back-off (250 ms, doubling to 4 s). In kiosk mode the program decides how long limen runs. Tests: `scenarios::launcher::*`, `lock::a_launcher_gone_while_locked_leaves_the_lock_in_place`.

### 7. Bindings at the lock screen

The volume, brightness and media keys and a keyboard-layout switch are wanted at the lock screen (to type a password in the other layout, to silence a song). They are the window manager's bindings, so the rule is limen's: which of them may trigger while locked, and what that may do.

**The rule.** While locked, a key binding triggers only if (a) the window manager marked it as working at the lock screen, and (b) `input::keyboard::may_take_from_the_lock` lets it take its key: the chord has Ctrl, Alt or Super, or its key types no character and is neither an editing key (BackSpace, Delete, Tab, Return, Escape, the arrows, Home, End, the keypad's) nor a modifier or level key (Shift, Caps Lock, AltGr, the group keys). A binding that triggers takes its key's press and release, as any binding does unlocked, and the window manager gets `pressed` and `released`; every other key goes to the lock surface (invariant 1). The input is not held for the window manager's update while locked: nothing it does can change where the lock's keys go. A shortcuts inhibitor is inactive while locked, so the "not inhibitable" switch does not matter there.

**Why (b).** The window manager is trusted to say what a binding does, not to read the password: (b) holds whatever it marks, so no marked binding can take a letter, a digit or a key the password field edits with, in any layout (`s` alone marked is refused; Super+S marked takes Super+S and leaves a plain `s` to the lock). Without the modifiers the password is typed with, only keys that type nothing qualify. A Ctrl or Alt chord the lock uses itself (Ctrl+U to clear the field) is lost to it if the user marks that chord; that is the user's explicit choice and leaks nothing.

**What a triggered binding cannot do.** Its action runs in the window manager, which while locked can change no keyboard focus away from the lock (invariant 1: `focus_window` and the like are refused at the choke point), shows nothing (invariant 3: only lock surfaces are drawn), hears no pointer, and cannot end the session (`exit_session` is ignored). A program it starts is an ordinary client: it cannot get the keyboard, draw over the lock or capture the screen (invariants 1 to 4). It still runs as the user, with the user's files, D-Bus and network: anyone at the locked computer can make it run by pressing the key. So the window manager's configuration marks, by default, only `switch-layout` and programs that only steer the sound, the backlight or the media player (victi-config: `victi-shell msg osd` volume, microphone and brightness orders, `playerctl` play-pause, play, pause, stop, next, previous); any other program needs `allow_when_locked = true` written by the user, and the manual says what that gives anyone at the keyboard. Window actions (closing, moving, focusing) cannot be marked at all: victi-config refuses `allow_when_locked` on anything but `spawn` and `switch-layout`, and metator runs nothing else for a press while locked.

**What the user does not see.** The volume and brightness on-screen display is a shell surface: like every surface but the lock's it is not drawn while locked. The change happens; it shows after the unlock, or on the lock program if it draws one.

**State today.** Revision 4 of the window-management protocol has no way to mark a binding (its text says no binding triggers while locked). limen keeps the switch on each binding, false, and applies the rule above to it; `Limen::set_key_binding_switches` sets it for tests. The request the next revision needs is in the work branch's report: `limen_key_binding_v1.set_switches(flags)` with a `when_locked` and a `not_inhibitable` bit, update state.

- **Tests:** `tests/lock/main.rs` (`a_binding_that_works_at_the_lock_screen_triggers_there_and_nothing_else_does`: the marked volume key and Super+S trigger and take their keys, a marked `s` alone and an unmarked Super+A go to the lock, a window opened and focused by the window manager afterwards gets no key and no pixel, the session's window gets nothing; `a_password_with_the_letters_of_bindings_that_work_there_unlocks`), `input::keyboard::tests` (`only_keys_a_password_does_not_need_may_be_taken_from_the_lock`, `the_switches_choose_what_is_matched`).

## The choke points in one table

| Invariant | Enforced in | Proven by |
|---|---|---|
| keys only to the holder's lock surface | `input::focus::KeyboardFocus` + `Limen::allowed_keyboard_target` | `lock_attack.rs` (every key of every client) |
| no grab while locked | `Limen::lock_guard_keyboard`, `lock_keyboard_clear`; request checks in `popup.rs`, `selection.rs`, `xdg.rs`, `keyboard_ext.rs` | `lock_attack.rs` |
| press serials are per client | `ClientProtocols::is_press_for` (noted where presses are delivered) | `lock_attack::a_serial_of_another_clients_press_grabs_nothing` |
| only lock surfaces drawn and hit | `Scene::visible_surfaces` (`scene/lock.rs`) | `tests/lock` frame read-back |
| `locked` after a presented locked frame | `Limen::lock_try_confirm`, `Backend::frame_shown` | `tests/lock`, `tests/nested` |
| a powered-off output wakes to the lock | `Backend::frame_shown` (powered off: covered), `output::power` (a modeset with a frame drawn anew) | `lock::monitors_off_while_locked_wake_to_the_lock`, `lock::a_lock_while_the_monitors_are_off_is_confirmed_and_wakes_to_the_lock` |
| captures show only the lock | `Limen::capture_policy` | `tests/capture` |
| who may lock | `protocol::lock::may_lock`, the launcher channel | `lock_attack.rs`, `shell.rs` |
| a binding at the lock takes no password key | `input::keyboard::may_take_from_the_lock` (in `Limen::handle_key`'s choice of bindings) | `tests/lock` (`a_password_with_the_letters_of_bindings_that_work_there_unlocks`) |
| held keys belong to the holder | `Limen::lock_holds_key` (`held_for`) | `lock_attack::keys_typed_after_the_lock_program_died_reach_no_one` |
| no client ends limen | `protocol::limits` | `cli.rs`, `shell.rs` |

## Residual risks

What the Linux desktop model leaves open, and what limen does not try to close:

- **Same-user ptrace.** limen, the launcher and metator are dumpable: a process of the user can ptrace limen and read every key, or take a descriptor out of a process with `pidfd_getfd` (the launcher's end of the launcher channel, metator's or victi-lock's Wayland connection) and act as that program. Only victi-lock and the greeter are non-dumpable. Making limen and the launcher non-dumpable (`PR_SET_DUMPABLE 0`) would close this cheaply; it also stops core dumps and same-user debugging, so it is left to a decision (recommended for installed builds).
- **Same-user everything else.** `kill` of the lock program (the session stays locked; only the launcher's next lock program can take over), `LD_PRELOAD` of programs the user starts, editing `~/.config` (metator bindings, autostart), the input method and virtual keyboard while unlocked: against attacker (a) the lock is a convenience, as the report says.
- **Standalone limen** (no `--launcher-fd`: tests, other sessions, development): any unsandboxed client may lock and take over (unlock still needs a key at its surface), and the window-manager socket is first come, first served after a restart.
- **The VT after limen exits** (a crash, `SIGKILL`, a GPU fault): the text console of whoever started the session, unless the launcher ends the login session (below; the state file tells it the lock state whatever the exit status). VT switching to another console works while locked, as on every compositor.
- **Sandboxes without a security context** (snap, firejail, toolbox) and X clients through xwayland-satellite are ordinary clients: they see the input method, data control and capture globals.
- **Debug builds** panic on a few integer overflows a client can cause with extreme coordinates (offsets, margins, regions near `i32::MAX`); release builds wrap. The hostile-client tests (`tests/robust`) cover them.
- **GPU cost.** A client can make frames expensive (large blur regions, many surfaces); that slows the lock screen too but shows nothing of the session.
- **DPMS.** A monitor whose own power saving blanks it while limen still drives it (limen did not power it off) shows its last frame when it wakes by itself; limen does not know, and such an output counts as presenting. Outputs limen powers off (`output::power`) count as covered and wake to a newly drawn frame.

## What other programs must do

limen's new behaviour is opt-in (`--launcher-fd`), so the session keeps working at every step if the changes land in this order:

1. **limen** (this branch). Without `--launcher-fd` nothing changes for the session except: sandboxed clients cannot lock or use layer-shell; a lock that took over unlocks only after a key (victi-lock's take-over does, after the password); limen stopped while locked exits with status 3 (the launcher treats it as any other exit); the debug socket must be in a private directory (the launcher's tests use a name in the runtime directory: fine; a fixed `/tmp/dbg` must become a name); the X display's sockets are limen's, so **the installed xwayland-satellite must take `-listenfd`** (0.8.3 does).
2. **victi-session launcher.**
   - Make a socket pair (close-on-exec on its own end) and start limen with `--launcher-fd N` (the other end inherited as N). Stop passing `--wm-socket`. limen still prints `LIMEN_WM_DISPLAY=`, now empty: keep waiting for that line.
   - For each start of metator: a new socket pair; send one end to limen over the channel with the role byte `w` (`limen::protocol::launcher::send_client`: one byte, one `SCM_RIGHTS` descriptor), close it, give metator the other end as `WAYLAND_SOCKET=fd` (not close-on-exec in the child). Stop setting `WAYLAND_DISPLAY`/`LIMEN_WM_DISPLAY` to the window-manager socket; keep `METATOR_CLIENT_DISPLAY` (the ordinary socket) and `METATOR_SOCKET`.
   - For each start of victi-lock (daemon or `--lock-now`): the same with the role byte `l`. The restart rule stays: start `victi-lock --lock-now` at once when it died holding the lock; it is now the only program that can take over.
   - Strip `WAYLAND_SOCKET` from every other child (it does already).
   - When limen exits with status 3, or in any other way while its state file says `locked` (a signal, an abort, a panic): end the login session (`loginctl terminate-session "$XDG_SESSION_ID"`), so that no logged-in console is left on the VT. The state file's path is the `LIMEN_STATE_FILE=` line limen prints at start (or pass `--state-file` with a path of the launcher's choosing).
   - Probe for the channel with `limen --features` (status 0, one feature per line on standard output; look for the line `launcher-fd`) instead of parsing `--help`.
   - Optionally read the channel: limen answers each handed-in client with its role byte (`w`, `l`) or `?` when it refused it, and says `L` when a lock begins and `U` at the unlock. A launcher that never reads loses nothing (limen drops replies the socket cannot take).
   - Status 4 means limen saw the channel close (or break for good) and stopped; the launcher keeps its end open for as long as the session runs.
   - Document `exec victi-session --backend drm` for console starts (better: a display manager), so the shell that started it is not left behind.
3. **victi-lock.** No change is needed to connect: `Connection::connect_to_env` takes `WAYLAND_SOCKET`. Recommended: after `locked`, set logind's `LockedHint` (`org.freedesktop.login1.Session.SetLockedHint(true)` on its own session; the session's owner may, without polkit) and clear it after the unlock; this is the lock state other programs can read without privileges (below). A plain `victi-lock` with no daemon answering can no longer lock under the session (the lock manager is hidden from it): it should say so instead of failing on the missing global.
4. **metator.** No change needed: it connects with `connect_to_env` (which takes `WAYLAND_SOCKET`) and already strips `WAYLAND_SOCKET` and `LIMEN_WM_DISPLAY` from the programs it starts. It must not derive anything else from `WAYLAND_DISPLAY` being the `-wm` socket (it takes the client display from `METATOR_CLIENT_DISPLAY`).
5. **victi-greeter-session.** Nothing required (its limen runs in a 0700 `mkdtemp` directory with one client). Optionally start its limen with `--launcher-fd` of a channel it never uses: then no window-manager socket exists and nobody can lock the greeter.
6. **victi-portal** (and anything else that needs the lock state): read logind's `LockedHint` of the session (`org.freedesktop.login1.Session.LockedHint`, readable without privileges), set by victi-lock as in 3. limen's own lock state (its state file, the `L`/`U` replies on the launcher channel) is for whoever started it, not a Wayland protocol: no existing unprivileged Wayland protocol carries one, and logind's hint is the standard place.
