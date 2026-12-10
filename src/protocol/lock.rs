//! `ext-session-lock-v1`: the screen lock.
//!
//! A lock program (`victi-lock`) asks for a lock; from that moment the scene
//! draws only lock surfaces, on a black background (`scene::lock`), and input
//! goes only to them. The program is told `locked` once every output shows
//! such a frame: the first frame submitted after the lock began has been
//! presented (DRM: its page flip came), or the output shows nothing at all.
//!
//! The rules, and where each is kept:
//!
//! - Only the current lock may unlock. smithay's handler for
//!   `ext_session_lock_v1` calls `SessionLockHandler::unlock` even after it
//!   has posted `invalid_unlock` (an unlock before `locked`), and the handler
//!   is not told which lock asked. So limen dispatches that interface itself
//!   ([`Dispatch`] below) and lets an `unlock_and_destroy` through only from
//!   the current lock after `locked` was sent; any other is a protocol error
//!   and changes nothing.
//! - A second lock while the current one's client is alive is refused
//!   (`finished`), and so are its lock surfaces, which are never shown.
//! - The lock client going away, or destroying its lock without unlocking,
//!   leaves the session locked and the outputs black. A new lock may then
//!   take over (it is told `locked` at once if the outputs are already
//!   covered).
//! - On lock: pointer grabs and pointer operations end, pointer and keyboard
//!   focus move to the lock surfaces (or nowhere), key and pointer bindings
//!   stop matching (`input`), the window manager is told `session_locked`,
//!   the renderer forgets its earlier frames (`Backend::forget_frames`), and
//!   screen capture follows (`Limen::capture_policy`: output captures show
//!   only the lock, window captures are black, captures on the GPU are
//!   cancelled).
//!   Ctrl+Alt+Backspace of the DRM backend is ignored; its VT switch keys
//!   still work.
//! - Lock surfaces are configured to their output's size, and again when it
//!   changes.
//!
//! The lock state is shown in the debug socket's `state` (`lock`), told
//! to the launcher over its channel (`protocol::launcher`, `L` and `U`),
//! and written to the state file ([`StateFile`]) at every lock and unlock,
//! so that it can be read from outside however limen ends.

use serde_json::{Value, json};
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::ext::session_lock::v1::server::{
            ext_session_lock_manager_v1::ExtSessionLockManagerV1,
            ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
            ext_session_lock_v1::{self, ExtSessionLockV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, Resource,
            backend::ClientId,
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
        },
    },
    utils::{SERIAL_COUNTER, Size},
    wayland::session_lock::{
        ExtLockSurfaceUserData, LockSurface, SessionLockHandler, SessionLockManagerGlobalData,
        SessionLockManagerState, SessionLockState, SessionLocker,
    },
};

use crate::Limen;

/// The lock as the protocol side sees it.
#[derive(Debug)]
pub struct SessionLock {
    manager: SessionLockManagerState,
    /// The lock whose surfaces are shown and which may unlock, while its
    /// client is alive.
    current: Option<ExtSessionLockV1>,
    /// Its confirmation, until `locked` is sent.
    pending: Option<SessionLocker>,
    /// `locked` was sent to `current`.
    confirmed: bool,
    /// The lock a `get_lock_surface` request is being handled for.
    handling: Option<ExtSessionLockV1>,
    /// The first frame of each output submitted after the lock began (or
    /// after the output joined, before `locked`): once every output of the
    /// layout has presented its one, the outputs are covered.
    first_lock_frames: Vec<(Output, u64)>,
    /// What the window manager was last told: its session and whether the
    /// session was locked.
    reported_to_wm: Option<(u64, bool)>,
    /// The keyboard target last worked out while locked.
    pub(crate) focus: Option<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
    /// Keys pressed while locked before the lock surface could take them
    /// (it has no buffer yet), and their releases: given to it once it has
    /// one. Never keys pressed before the lock began.
    held_keys: std::collections::VecDeque<(u32, bool)>,
    /// Keys whose press is in `held_keys`.
    held_down: std::collections::HashSet<u32>,
    /// The lock `held_keys` were typed for: they go to its surface only.
    held_for: Option<ExtSessionLockV1>,
    /// How many locks were taken over from a client that went away.
    pub takeovers: u64,
    /// Only the launcher's lock program may lock (`--launcher-fd` without
    /// `--allow-any-lock-client`).
    trusted_only: bool,
    /// The current lock took over from a client that went away: it may
    /// unlock only after one of its lock surfaces got a key.
    taken_over: bool,
    /// A key was delivered to a lock surface of the current lock.
    key_delivered: bool,
    /// Tests: every rendered frame, read back, and whether it was made while
    /// locked ([`Limen::record_lock_frames`]).
    pub frames: Option<Vec<RecordedFrame>>,
    /// The bytes of the pictures in `frames`.
    pub frames_bytes: usize,
    /// Frames not kept since the last `recorded-frames`, `frames` being
    /// at `frames_budget`.
    pub frames_dropped: u64,
    /// The most picture bytes `frames` keeps: [`RECORD_BUDGET`] (tests of
    /// the bound set less).
    pub frames_budget: usize,
}

/// The most picture bytes `record-frames` keeps until they are taken
/// (`recorded-frames`): a frame past it is not kept but counted
/// (`dropped`). Without a bound a test that never took them (it failed
/// half-way, or recorded once and went on) had limen keep every frame of
/// the rest of its run: 17 GiB resident, and the kernel killed it.
pub const RECORD_BUDGET: usize = 2 << 30;

/// One rendered frame, kept for tests.
#[derive(Debug, Clone)]
pub struct RecordedFrame {
    /// The output it was made for.
    pub output: String,
    /// The number the backend gave it (per output).
    pub number: u64,
    pub locked: bool,
    /// `locked` had been sent when it was made.
    pub confirmed: bool,
    pub image: crate::render::capture::RgbaImage,
}

/// Whether `client` may see the lock manager and lock.
/// Never a sandboxed client: a lock screen is the one place the
/// password is typed, and a lock that holds the session decides when it
/// ends. With the launcher's lock program trusted (`trusted_only`), only
/// that program; otherwise (standalone use) any unsandboxed client.
pub fn may_lock(client: &Client, trusted_only: bool) -> bool {
    let Some(data) = client.get_data::<crate::state::ClientState>() else {
        return false;
    };
    if data.security_context.is_some()
        || super::security::withheld(client, "ext_session_lock_manager_v1")
    {
        return false;
    }
    data.locker || !trusted_only
}

impl SessionLock {
    pub fn new(display: &DisplayHandle, trusted_only: bool) -> Self {
        let manager = SessionLockManagerState::new::<Limen, _>(display, move |client| {
            may_lock(client, trusted_only)
        });
        Self {
            manager,
            current: None,
            pending: None,
            confirmed: false,
            handling: None,
            first_lock_frames: Vec::new(),
            reported_to_wm: None,
            focus: None,
            held_keys: std::collections::VecDeque::new(),
            held_down: std::collections::HashSet::new(),
            held_for: None,
            takeovers: 0,
            trusted_only,
            taken_over: false,
            key_delivered: false,
            frames: None,
            frames_bytes: 0,
            frames_dropped: 0,
            frames_budget: RECORD_BUDGET,
        }
    }

    /// Whether the current lock's client is still there.
    pub fn client_alive(&self) -> bool {
        self.current.as_ref().is_some_and(|l| l.is_alive())
    }

    /// A key reached a surface of the current lock (`input::focus`).
    pub(crate) fn key_delivered(&mut self) {
        self.key_delivered = true;
    }

    /// Whether `locked` has been sent to the current lock.
    pub fn confirmed(&self) -> bool {
        self.confirmed && self.client_alive()
    }
}

/// How many key events typed before the lock surface has a buffer are kept
/// for it.
const HELD_KEYS: usize = 64;

/// The lock state file: one line, `locked` or `unlocked`, written when
/// limen starts and at every lock and unlock (a new file renamed over the
/// old one, mode 0600, so a reader sees one or the other whole), and left
/// in place when limen exits, whatever way it does (a panic, an abort, a
/// signal, a GPU fault): whoever started limen reads the last state there
/// afterwards. "locked" means a lock began (from then on only lock surfaces
/// are drawn) and no unlock followed. Only written into a directory that is
/// the user's own with mode 0700 (the runtime directory).
#[derive(Debug)]
pub struct StateFile {
    path: std::path::PathBuf,
}

impl StateFile {
    /// The state file `asked` (`--state-file`: a name in the runtime
    /// directory or an absolute path; by default the socket's path with
    /// `.state` appended), written as unlocked. `None` (and logged) where
    /// it cannot be.
    pub fn open(
        asked: Option<&str>,
        runtime_dir: Option<&std::path::Path>,
        socket: &std::path::Path,
    ) -> Option<Self> {
        use std::path::PathBuf;
        let path = match asked {
            Some(path) if path.contains('/') => PathBuf::from(path),
            Some(name) => runtime_dir
                .map(std::path::Path::to_path_buf)
                .or_else(|| {
                    std::env::var_os("XDG_RUNTIME_DIR")
                        .filter(|d| !d.is_empty())
                        .map(PathBuf::from)
                })?
                .join(name),
            None => {
                let mut path = socket.as_os_str().to_owned();
                path.push(".state");
                PathBuf::from(path)
            }
        };
        let file = Self { path };
        match file.check().and_then(|()| file.write(false)) {
            Ok(()) => Some(file),
            Err(err) => {
                tracing::error!(
                    path = %file.path.display(),
                    "no lock state file: {err:#}"
                );
                None
            }
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Whether the file's directory is private to this user.
    fn check(&self) -> anyhow::Result<()> {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(self.path.is_absolute(), "the path is not absolute");
        let dir = self
            .path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("the path has no directory"))?;
        let meta = std::fs::metadata(dir)?;
        anyhow::ensure!(
            meta.uid() == rustix::process::getuid().as_raw() && meta.mode() & 0o077 == 0,
            "its directory {} is not the user's own with mode 0700",
            dir.display()
        );
        Ok(())
    }

    /// Writes the state: a new file, renamed over the old one.
    pub fn write(&self, locked: bool) -> anyhow::Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let mut temporary = self.path.as_os_str().to_owned();
        temporary.push(format!(".{}.new", std::process::id()));
        let temporary = std::path::PathBuf::from(temporary);
        let _ = std::fs::remove_file(&temporary);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(if locked { b"locked\n" } else { b"unlocked\n" })?;
        drop(file);
        std::fs::rename(&temporary, &self.path)?;
        Ok(())
    }
}

/// The lock surface size for an output: its logical size.
fn output_size(output: &Output) -> Size<u32, smithay::utils::Logical> {
    let size = crate::output::logical_size(output);
    Size::from((size.w.max(1) as u32, size.h.max(1) as u32))
}

impl Limen {
    /// The outputs the session lock keeps entries for (the first locked
    /// frame each must show), by name; see `Limen::output_residue`.
    pub(crate) fn lock_output_entries(&self) -> Vec<(&'static str, String)> {
        self.session_lock
            .first_lock_frames
            .iter()
            .map(|(o, _)| ("first lock frames", o.name()))
            .collect()
    }

    /// Called after every dispatch: confirms a lock once the outputs are
    /// covered, notices a lock client that went away, keeps lock surfaces
    /// configured to their output and focus on them.
    pub(crate) fn lock_after_dispatch(&mut self) {
        let lock = &mut self.session_lock;
        if lock.current.as_ref().is_some_and(|l| !l.is_alive()) {
            tracing::warn!("the lock client went away without unlocking; the session stays locked");
            lock.current = None;
            // Its confirmation goes to an object that no longer exists.
            lock.pending = None;
            lock.confirmed = false;
            // Keys kept for its surface die with it.
            self.lock_forget_keys();
        }
        if !self.scene.lock.is_locked() {
            return;
        }
        if self.scene.lock.prune() {
            self.mark_changed();
        }
        // A grab some request installed during this dispatch ends here at
        // the latest (popup and input-method grabs are refused while locked
        // anyway); the focus is checked again.
        self.lock_guard_keyboard();
        self.lock_configure_surfaces();
        self.lock_try_confirm();
        let target = self.scene.lock.keyboard_target(
            self.scene.outputs(),
            self.scene
                .output_at((self.input.pointer[0], self.input.pointer[1]).into()),
            self.session_lock.focus.as_ref(),
        );
        if target != self.session_lock.focus {
            self.session_lock.focus = target;
            self.refresh_keyboard_focus();
            self.update_pointer_focus();
            if self.session_lock.focus.is_some() {
                self.lock_replay_keys();
            }
        }
    }

    /// The lock's keyboard invariant, checked where every key, `enter` and
    /// `modifiers` event is sent (`input::focus`): while the session is
    /// locked, a surface may have the keyboard only if it is a live lock
    /// surface of the lock that holds the session, from that lock's client.
    /// With no live holder (the lock program died) no surface may. Unlocked,
    /// any surface may (focus is the window manager's business).
    pub(crate) fn allowed_keyboard_target(&self, surface: &WlSurface) -> bool {
        if !self.scene.lock.is_locked() {
            return true;
        }
        let Some(holder) = self.session_lock.current.as_ref().filter(|l| l.is_alive()) else {
            return false;
        };
        surface.is_alive()
            && surface.id().same_client_as(&holder.id())
            && self
                .scene
                .lock
                .entries()
                .iter()
                .any(|e| e.surface.alive() && e.surface.wl_surface() == surface)
    }

    /// Keeps the keyboard where the invariant above allows, while locked:
    /// ends any keyboard grab (a popup's, the input method's: nothing may
    /// grab the keyboard while locked, and a grab decides where keys go
    /// without asking the focus) and moves the focus off any surface that
    /// may not have it. Called when the lock begins or is taken over, after
    /// every dispatch, and before every key.
    pub(crate) fn lock_guard_keyboard(&mut self) {
        if !self.scene.lock.is_locked() {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.is_grabbed() {
            tracing::info!("a keyboard grab while locked: ended");
            keyboard.unset_grab(self);
        }
        let wanted = self
            .session_lock
            .focus
            .clone()
            .filter(|s| self.allowed_keyboard_target(s));
        if keyboard.current_focus().map(|f| f.0) != wanted {
            self.input.keyboard_focus = wanted.clone();
            keyboard.set_focus(self, wanted.map(Into::into), SERIAL_COUNTER.next_serial());
        }
    }

    /// Whether the keyboard is as the invariant wants it right before a key
    /// is forwarded (just after [`Self::lock_guard_keyboard`]): no grab, and
    /// a focus that is allowed or none. False only through a bug; the key is
    /// then dropped (and debug builds panic).
    pub(crate) fn lock_keyboard_clear(&self) -> bool {
        if !self.scene.lock.is_locked() {
            return true;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return true;
        };
        let clear = !keyboard.is_grabbed()
            && keyboard
                .current_focus()
                .is_none_or(|f| self.allowed_keyboard_target(&f.0));
        debug_assert!(clear, "a key while locked with a grab or a foreign focus");
        clear
    }

    /// While locked and the lock surface cannot take keys yet (no buffer),
    /// keeps a key typed since the lock began for it (at most
    /// [`HELD_KEYS`]); true if the key was kept (or dropped as one too
    /// many). The release of a key pressed before the lock is not kept: it
    /// goes through, to nobody.
    ///
    /// Keys are kept only for the lock that holds the session while they
    /// are typed: with no live lock client (it died,
    /// and the screen is black) a key goes to nobody and is not kept, and
    /// what was kept is forgotten when that client goes or another lock
    /// takes over, so it is never given to a different client.
    pub(crate) fn lock_holds_key(&mut self, code: u32, pressed: bool) -> bool {
        if !self.scene.lock.is_locked()
            || self.session_lock.focus.is_some()
            || !self.session_lock.client_alive()
        {
            return false;
        }
        let lock = &mut self.session_lock;
        if lock.held_for != lock.current {
            lock.held_keys.clear();
            lock.held_down.clear();
            lock.held_for = lock.current.clone();
        }
        if pressed {
            if lock.held_keys.len() < HELD_KEYS {
                lock.held_keys.push_back((code, true));
                lock.held_down.insert(code);
            }
            return true;
        }
        if lock.held_down.remove(&code) {
            lock.held_keys.push_back((code, false));
            return true;
        }
        false
    }

    /// Gives the lock surface, which has just become able to take them, the
    /// keys typed for it.
    fn lock_replay_keys(&mut self) {
        let keys = std::mem::take(&mut self.session_lock.held_keys);
        self.session_lock.held_down.clear();
        let held_for = self.session_lock.held_for.take();
        if held_for.is_none() || held_for != self.session_lock.current {
            return;
        }
        // Keys as the seat got them: the remap table was passed already
        // (and does not apply while locked).
        for (code, pressed) in keys {
            self.deliver_key(code, pressed);
        }
    }

    fn lock_forget_keys(&mut self) {
        self.session_lock.held_keys.clear();
        self.session_lock.held_down.clear();
        self.session_lock.held_for = None;
    }

    /// Tests: from now on every rendered frame is read back and kept in
    /// `session_lock.frames`, so a test can look at each one, not only the
    /// last. Slow; for small outputs.
    pub fn record_lock_frames(&mut self) {
        self.session_lock.frames.get_or_insert_with(Vec::new);
    }

    /// Tests: recording ends; the frames not taken yet go.
    pub fn stop_recording_lock_frames(&mut self) {
        let lock = &mut self.session_lock;
        lock.frames = None;
        lock.frames_bytes = 0;
        lock.frames_dropped = 0;
    }

    /// Tests: the kept frames, taken (recording goes on), and how many
    /// were not kept since the last time for want of room.
    pub fn take_recorded_lock_frames(&mut self) -> (Vec<RecordedFrame>, u64) {
        let lock = &mut self.session_lock;
        let frames = lock.frames.as_mut().map(std::mem::take).unwrap_or_default();
        lock.frames_bytes = 0;
        (frames, std::mem::take(&mut lock.frames_dropped))
    }

    /// After a frame of `output` was rendered (`output_due`).
    pub(crate) fn lock_record_frame(&mut self, output: &Output, locked: bool) {
        if self.session_lock.frames.is_none() {
            return;
        }
        if self.session_lock.frames_bytes >= self.session_lock.frames_budget {
            if self.session_lock.frames_dropped == 0 {
                tracing::warn!(
                    "record-frames: {} MiB of frames not taken; further frames are not kept",
                    self.session_lock.frames_budget >> 20
                );
            }
            self.session_lock.frames_dropped += 1;
            return;
        }
        let image = match self.read_output_frame(output) {
            Ok(image) => image,
            Err(e) => {
                tracing::error!("reading a frame back for the record: {e:#}");
                return;
            }
        };
        let frame = RecordedFrame {
            output: output.name(),
            number: self.backend.frames_submitted(output),
            locked,
            confirmed: self.session_lock.confirmed(),
            image,
        };
        if let Some(frames) = &mut self.session_lock.frames {
            self.session_lock.frames_bytes += frame.image.pixels.len();
            frames.push(frame);
        }
    }

    /// Sends `locked` when every output is covered.
    fn lock_try_confirm(&mut self) {
        let lock = &mut self.session_lock;
        if lock.pending.is_none() || !lock.current.as_ref().is_some_and(|l| l.is_alive()) {
            return;
        }
        // Every output of the layout (none: covered at once).
        let covered = self.scene.outputs().iter().all(|output| {
            lock.first_lock_frames
                .iter()
                .find(|(o, _)| o == output)
                .is_some_and(|(_, n)| self.backend.frame_shown(output, *n))
        });
        if covered && let Some(locker) = lock.pending.take() {
            locker.lock();
            lock.confirmed = true;
            tracing::info!("session locked");
        }
    }

    /// An output joined the layout. While locked it shows black until its
    /// lock surface has a buffer (the scene's rule); before `locked` was
    /// sent, the lock also waits for its first frame.
    pub(crate) fn lock_output_added(&mut self, output: &Output) {
        if !self.scene.lock.is_locked() {
            return;
        }
        let n = self.backend.frames_submitted(output) + 1;
        let frames = &mut self.session_lock.first_lock_frames;
        frames.retain(|(o, _)| o != output);
        frames.push((output.clone(), n));
        self.backend.forget_frames();
    }

    /// An output left the layout: its first locked frame is no longer
    /// waited for (an output that comes back is waited for again,
    /// `lock_output_added`).
    pub(crate) fn lock_output_removed(&mut self, output: &Output) {
        self.session_lock
            .first_lock_frames
            .retain(|(o, _)| o != output);
    }

    /// Gives every lock surface its output's size, when it differs from the
    /// one last sent.
    fn lock_configure_surfaces(&mut self) {
        for entry in self.scene.lock.entries_mut() {
            if !entry.surface.alive() {
                continue;
            }
            let size = output_size(&entry.output);
            if entry.configured != Some((size.w, size.h)) {
                entry.configured = Some((size.w, size.h));
                entry.surface.with_pending_state(|s| s.size = Some(size));
                entry.surface.send_configure();
            }
        }
    }

    /// The session becomes locked: the scene shows only lock surfaces, input
    /// is taken away from the session.
    fn lock_begin(&mut self) {
        tracing::info!("locking the session");
        self.scene.lock.lock();
        // The last unlock's fading picture, if one still runs, goes.
        self.scene.effects.veil = None;
        self.lock_state_changed(true);
        self.session_lock.first_lock_frames = self
            .scene
            .outputs()
            .iter()
            .map(|o| (o.clone(), self.backend.frames_submitted(o) + 1))
            .collect();
        self.backend.forget_frames();
        self.session_lock.focus = None;
        self.lock_forget_keys();
        // Captures already on the GPU are cancelled before anything more is
        // handed out; window captures go black.
        self.capture_poll();

        // Every grab ends. The keyboard's first: a popup's pointer grab,
        // when it ends, hands the keyboard back to the popup's root, which
        // it must not do while locked. Then the pointer: no implicit grab
        // keeps a window under it, no drag goes on, no pointer operation
        // sends its motion to the window manager.
        self.input.pointer_op = None;
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.is_grabbed()
        {
            keyboard.unset_grab(self);
        }
        if let Some(pointer) = self.seat.get_pointer()
            && pointer.is_grabbed()
        {
            let time = self.input.time_ms();
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
        }
        // Touches held from before the lock end.
        self.cancel_touches();
        self.lock_guard_keyboard();
        self.refresh_keyboard_focus();
        self.update_pointer_focus();
        self.mark_changed();
    }

    /// The current lock unlocked: back to the normal scene.
    fn lock_end(&mut self) {
        tracing::info!("session unlocked");
        // The person is authenticated (the lock client unlocks only then):
        // the lock's last picture fades out over the session, unless motion
        // is off or reduced. Taken while the scene still shows only the lock.
        if self
            .clients
            .motion
            .resolve(&self.clients.appearance)
            .enabled
        {
            let now = self.backend.now();
            // A window's closing timing (`[motion.shaders] close_*`, which
            // a look may set), held to 300 ms: the person is waiting.
            let mut timing = self.effect_shaders.close;
            timing.duration = timing.duration.min(std::time::Duration::from_millis(300));
            if self.scene.start_veil(now, timing, self.renderer.gpu.id) {
                tracing::debug!("the lock's picture fades out");
            }
        }
        self.scene.lock.unlock();
        self.lock_state_changed(false);
        let lock = &mut self.session_lock;
        lock.current = None;
        lock.pending = None;
        lock.confirmed = false;
        lock.taken_over = false;
        lock.key_delivered = false;
        lock.first_lock_frames.clear();
        lock.focus = None;
        self.lock_forget_keys();
        self.backend.forget_frames();
        self.capture_poll();
        self.refresh_keyboard_focus();
        self.update_pointer_focus();
        self.mark_changed();
        // A launcher that went while the session was locked: limen stops
        // now (`protocol::launcher`).
        self.launcher_stop_if_gone();
    }

    /// The lock state changed: written to the state file, told to the
    /// launcher.
    fn lock_state_changed(&mut self, locked: bool) {
        crate::SESSION_LOCKED.store(locked, std::sync::atomic::Ordering::Release);
        if let Some(file) = &self.state_file
            && let Err(err) = file.write(locked)
        {
            tracing::error!(path = %file.path().display(), "writing the lock state file: {err}");
        }
        self.launcher_reply(if locked {
            crate::protocol::launcher::REPLY_LOCKED
        } else {
            crate::protocol::launcher::REPLY_UNLOCKED
        });
    }

    /// Whether the window manager should hear `session_locked` or
    /// `session_unlocked` in its next update.
    pub(crate) fn wm_lock_report_due(&self) -> bool {
        let Some(session) = &self.wm.session else {
            return false;
        };
        let locked = self.scene.lock.is_locked();
        match self.session_lock.reported_to_wm {
            Some((id, reported)) if id == session.id => reported != locked,
            // A new window manager hears of a lock in its first update.
            _ => locked,
        }
    }

    /// Sends the lock state to the window manager if it changed; called
    /// while an update's events are sent.
    pub(crate) fn wm_report_lock(
        &mut self,
        manager: &limen_protocols::window_management::server::limen_window_manager_v1::LimenWindowManagerV1,
        session: u64,
    ) {
        let due = self.wm_lock_report_due();
        let locked = self.scene.lock.is_locked();
        if due {
            if locked {
                manager.session_locked();
            } else {
                manager.session_unlocked();
            }
        }
        self.session_lock.reported_to_wm = Some((session, locked));
    }

    /// The lock in the debug socket's `state`.
    pub fn lock_debug_state(&self) -> Value {
        let lock = &self.session_lock;
        let surfaces: Vec<Value> = self
            .scene
            .lock
            .entries()
            .iter()
            .filter(|e| e.surface.alive())
            .map(|e| {
                let size = crate::scene::tree::surface_size(e.surface.wl_surface());
                json!({
                    "output": e.output.name(),
                    "configured": e.configured.map(|(w, h)| [w, h]),
                    "size": [size.w, size.h],
                })
            })
            .collect();
        json!({
            "locked": self.scene.lock.is_locked(),
            "confirmed": lock.confirmed(),
            "client": lock.client_alive(),
            "surfaces": surfaces,
            "takeovers": lock.takeovers,
        })
    }
}

impl SessionLockHandler for Limen {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock.manager
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        let lock_client = confirmation.ext_session_lock().client();
        if !lock_client
            .as_ref()
            .is_some_and(|c| may_lock(c, self.session_lock.trusted_only))
        {
            // The global is not shown to such a client; refused all the
            // same, also for a take-over.
            tracing::warn!("a lock from a client that may not lock was refused");
            drop(confirmation);
            return;
        }
        if self.session_lock.client_alive() {
            // Another lock holds the session; dropping the confirmation
            // sends `finished`.
            tracing::warn!("a second lock was refused: the session is already locked");
            drop(confirmation);
            return;
        }
        let was_locked = self.scene.lock.is_locked();
        let lock = &mut self.session_lock;
        lock.current = Some(confirmation.ext_session_lock().clone());
        lock.pending = Some(confirmation);
        lock.confirmed = false;
        lock.taken_over = was_locked;
        lock.key_delivered = false;
        if was_locked {
            // Taking over a lock whose client went away: the outputs are
            // already black, so it is confirmed as soon as they are covered.
            // Nothing typed before it existed is its.
            lock.held_keys.clear();
            lock.held_down.clear();
            lock.held_for = None;
            lock.takeovers += 1;
            tracing::info!("a new lock client takes over the locked session");
            self.mark_changed();
        } else {
            self.lock_begin();
        }
        self.lock_try_confirm();
    }

    fn unlock(&mut self) {
        // Reached only through the check in `Dispatch` below.
        self.lock_end();
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        let lock = &self.session_lock;
        let current = lock.handling.is_some() && lock.handling == lock.current;
        if !current {
            // A refused lock's surface: never configured, never shown.
            return;
        }
        let Some(output) = Output::from_resource(&output) else {
            tracing::debug!("a lock surface for an output that is gone");
            return;
        };
        let size = output_size(&output);
        // smithay sends the configure after this returns.
        surface.with_pending_state(|s| s.size = Some(size));
        self.scene.lock.add(surface, output);
        if let Some(entry) = self.scene.lock.entries_mut().last_mut() {
            entry.configured = Some((size.w, size.h));
        }
        self.mark_changed();
    }
}

// The manager global, the manager and lock surfaces go to smithay as they
// are; `ext_session_lock_v1` goes through the check below first.
smithay::reexports::wayland_server::delegate_global_dispatch!(Limen: [
    ExtSessionLockManagerV1: SessionLockManagerGlobalData
] => SessionLockManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [
    ExtSessionLockManagerV1: ()
] => SessionLockManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [
    ExtSessionLockSurfaceV1: ExtLockSurfaceUserData
] => SessionLockManagerState);

impl Dispatch<ExtSessionLockV1, SessionLockState> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        lock: &ExtSessionLockV1,
        request: ext_session_lock_v1::Request,
        data: &SessionLockState,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let is_current = state.session_lock.current.as_ref() == Some(lock);
        match &request {
            ext_session_lock_v1::Request::UnlockAndDestroy => {
                if !(is_current && state.session_lock.confirmed) {
                    tracing::warn!("an unlock from a lock that does not hold the session");
                    lock.post_error(
                        ext_session_lock_v1::Error::InvalidUnlock,
                        "this lock does not hold a locked session",
                    );
                    return;
                }
                if state.session_lock.taken_over && !state.session_lock.key_delivered {
                    // A take-over unlocks only after someone typed at its
                    // surface: a client waiting for
                    // the lock program to die cannot unlock at once.
                    tracing::warn!("an unlock from a lock that took over and got no key yet");
                    lock.post_error(
                        ext_session_lock_v1::Error::InvalidUnlock,
                        "a lock that took over may unlock only after a key reached its surface",
                    );
                    return;
                }
            }
            ext_session_lock_v1::Request::GetLockSurface { .. } => {
                state.session_lock.handling = Some(lock.clone());
            }
            ext_session_lock_v1::Request::Destroy if is_current => {
                // Destroyed without unlocking: the session stays locked,
                // as when the client goes away (`lock_after_dispatch`).
                tracing::warn!("the lock was destroyed without unlocking");
            }
            _ => {}
        }
        <SessionLockManagerState as Dispatch<ExtSessionLockV1, SessionLockState, Self>>::request(
            state, client, lock, request, data, dh, data_init,
        );
        state.session_lock.handling = None;
    }

    fn destroyed(
        state: &mut Self,
        client: ClientId,
        lock: &ExtSessionLockV1,
        data: &SessionLockState,
    ) {
        <SessionLockManagerState as Dispatch<ExtSessionLockV1, SessionLockState, Self>>::destroyed(
            state, client, lock, data,
        );
    }
}
