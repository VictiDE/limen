//! The client-facing protocols that real applications need beyond the core
//! (surface extras, cursor, seat extensions, shell extras), kept together so
//! that `Limen` holds them in one field, and the per-frame work they need.

use smithay::{
    output::Output,
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    utils::{Monotonic, Time},
    wayland::cursor_shape::CursorShapeManagerState,
};

use super::{
    keyboard_ext::KeyboardGlobals, pointer_ext::PointerGlobals, selection::SelectionGlobals,
    shell_ext::ShellGlobals, surface::SurfaceGlobals,
};
use crate::{
    Limen,
    cursor::{CursorDraw, CursorState},
    scene::{Owner, SceneSurface, tree::plain_surface_tree},
};

/// The largest client cursor surface limen draws as it is, in logical
/// pixels on each side (`Limen::cursor_surface_allowed`).
pub const MAX_CURSOR_SIDE: i32 = 128;

/// Options of the client protocols.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// The headless output's scale, fractional values allowed.
    pub scale: f64,
    /// Draw the cursor into headless frames (the DRM backend always does).
    pub draw_cursor: bool,
    /// The cursor theme and size when `XCURSOR_THEME` and `XCURSOR_SIZE`
    /// do not say.
    pub cursor_theme: Option<String>,
    pub cursor_size: Option<u32>,
    /// Start `xwayland-satellite` (`crate::xwayland`).
    pub xwayland: Option<crate::xwayland::XwaylandOptions>,
    /// Where the settings come from (`crate::config`).
    pub config: crate::config::ConfigOptions,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            scale: 1.0,
            draw_cursor: false,
            cursor_theme: None,
            cursor_size: None,
            xwayland: None,
            config: Default::default(),
        }
    }
}

/// The state of the client protocols.
#[derive(Debug)]
pub struct ClientProtocols {
    pub surface: SurfaceGlobals,
    pub cursor_shape: CursorShapeManagerState,
    pub cursor: CursorState,
    pub selection: SelectionGlobals,
    pub pointer: PointerGlobals,
    pub keyboard: KeyboardGlobals,
    pub security: smithay::wayland::security_context::SecurityContextState,
    pub shell: ShellGlobals,
    /// The running `xwayland-satellite`, if limen started one.
    pub xwayland: Option<crate::xwayland::Satellite>,
    /// Settings the command line gave, which the file does not change.
    pub config_pinned: crate::config::Pinned,
    /// `--scale`: every output's scale when pinned.
    pub default_scale: f64,
    pub config_watch: Option<crate::config::ConfigWatch>,
    /// Where `limen.toml` is, and where the system's keyboard settings
    /// are read from (`crate::config::keymap`).
    pub config_dir: Option<std::path::PathBuf>,
    pub system_root: Option<std::path::PathBuf>,
    /// Where the keymap in use came from: `limen.toml`, `localed` or
    /// `default`.
    pub keymap_source: &'static str,
    /// `victi.toml`'s watcher.
    pub shared_watch: Option<crate::config::ConfigWatch>,
    /// The shared `[appearance]` last applied.
    pub appearance: victi_config::Appearance,
    /// `limen.toml`'s `[motion]` last applied (resolved against
    /// `appearance`).
    pub motion: victi_config::MotionConfig,
    /// The client hooks last heard of a keyboard focus.
    pub focus_seen: bool,
    /// The serials of the latest presses (buttons, keys, touches) and the
    /// client each was delivered to: popup grabs and other requests "in
    /// response to user input" must name one of their own client's.
    pub press_serials: std::collections::VecDeque<(
        smithay::utils::Serial,
        smithay::reexports::wayland_server::backend::ClientId,
    )>,
}

impl ClientProtocols {
    /// Records the serial of a button, key or touch press delivered to a
    /// surface of `client`. Called where the event is sent (keys:
    /// `input::focus`), so a press no client received (a binding's, one
    /// typed while nothing has focus) is usable by nobody.
    pub fn note_press(
        &mut self,
        serial: smithay::utils::Serial,
        client: smithay::reexports::wayland_server::backend::ClientId,
    ) {
        if self.press_serials.len() >= 16 {
            self.press_serials.pop_front();
        }
        self.press_serials.push_back((serial, client));
    }

    /// Whether `serial` is one of the latest presses, and was delivered to
    /// `client` (a serial seen by another client, or
    /// guessed from the global counter, is worth nothing).
    pub fn is_press_for(
        &self,
        serial: smithay::utils::Serial,
        client: &smithay::reexports::wayland_server::backend::ClientId,
    ) -> bool {
        self.press_serials
            .iter()
            .any(|(s, c)| *s == serial && c == client)
    }
}

impl ClientProtocols {
    pub fn new(dh: &DisplayHandle, options: &ClientOptions, draw_cursor: bool) -> Self {
        Self {
            surface: SurfaceGlobals::new(dh),
            cursor_shape: super::cursor::new_global(dh),
            cursor: CursorState::new(
                options.cursor_theme.as_deref(),
                options.cursor_size,
                draw_cursor || options.draw_cursor,
            ),
            press_serials: Default::default(),
            focus_seen: false,
            selection: SelectionGlobals::new(dh),
            pointer: PointerGlobals::new(dh),
            keyboard: KeyboardGlobals::new(dh),
            security: super::security::new_global(dh),
            shell: ShellGlobals::new(dh),
            xwayland: None,
            config_pinned: options.config.pinned,
            default_scale: options.scale,
            config_watch: None,
            config_dir: options.config.dir.clone(),
            system_root: options.config.system_root.clone(),
            keymap_source: "default",
            shared_watch: None,
            appearance: Default::default(),
            motion: Default::default(),
        }
    }
}

/// Sets an output's scale, snapped to a multiple of 1/120
/// (`output::snap_scale`; whole values become `Scale::Integer`, the others
/// `Scale::Fractional`).
pub fn set_output_scale(output: &Output, scale: f64) {
    use smithay::output::Scale;
    let n = crate::output::scale_120(scale);
    let scale = if n.is_multiple_of(120) {
        Scale::Integer((n / 120) as i32)
    } else {
        Scale::Fractional(f64::from(n) / crate::output::SCALE_DENOMINATOR)
    };
    output.change_current_state(None, None, Some(scale), None);
}

impl Limen {
    /// Every root surface of the scene: windows (with their decorations and
    /// popups), shell surfaces, layer surfaces (with their popups).
    pub fn scene_roots(&self) -> Vec<WlSurface> {
        use smithay::desktop::PopupManager;
        let mut roots = Vec::new();
        let with_popups = |roots: &mut Vec<WlSurface>, surface: &WlSurface| {
            roots.push(surface.clone());
            for (popup, _) in PopupManager::popups_for_surface(surface) {
                roots.push(popup.wl_surface().clone());
            }
        };
        for node in self.scene.toplevels() {
            with_popups(&mut roots, node.wl_surface());
            roots.extend(node.decorations.iter().map(|d| d.surface.clone()));
        }
        roots.extend(self.scene.shells().map(|s| s.surface.clone()));
        for layer in self.scene.layers() {
            with_popups(&mut roots, layer.surface.wl_surface());
        }
        roots
    }

    /// Adds what `output`'s frame draws over the scene (a drag icon, the
    /// cursor's surface) to `surfaces`, where it meets the output, and
    /// returns the named cursor's quad, if the cursor is drawn there. Each
    /// output draws the cursor at its own scale, also while it straddles a
    /// seam.
    pub(crate) fn frame_overlays(
        &mut self,
        surfaces: &mut Vec<SceneSurface>,
        output: &Output,
        scale: f64,
    ) -> Vec<CursorDraw> {
        let area = crate::output::logical_area(output);
        let meets = |s: &SceneSurface| crate::output::overlap(s.dst, area) > 0.0;
        // The drag icon, drawn with or without a cursor: over every
        // surface but VictiDE's dialogs (a program's drag icon could
        // otherwise be a picture laid over a password dialog), and under
        // the band, which the frame draws last.
        if let Some((icon, origin)) = self.dnd_icon() {
            let at = surfaces
                .iter()
                .position(|s| match s.owner {
                    Owner::Layer(id) => self
                        .scene
                        .layer(id)
                        .is_some_and(crate::input::exclusive::dialog_layer),
                    _ => false,
                })
                .unwrap_or(surfaces.len());
            let icon: Vec<SceneSurface> = plain_surface_tree(&icon, origin, Owner::Cursor)
                .into_iter()
                .filter(meets)
                .collect();
            surfaces.splice(at..at, icon);
        }
        if !self.clients.cursor.draw {
            return Vec::new();
        }
        self.cursor_draw(self.input.pointer, scale)
            .filter(|c| crate::output::overlap(c.dst, area) > 0.0)
            .into_iter()
            .collect()
    }

    /// Whether a client's cursor surface is drawn as it is, with its
    /// origin at `origin` (global logical coordinates); if not, limen
    /// draws its own arrow there. It is drawn when:
    ///
    /// - the session is not locked, or it is the lock client's (the one
    ///   with pointer focus): never a session client's over the lock;
    /// - it is at most [`MAX_CURSOR_SIDE`] logical pixels on each side, at
    ///   any scale (the largest cursor a desktop offers, GNOME's and KDE's
    ///   biggest accessibility size, is 96; anything bigger is a picture
    ///   laid over the screen, not a pointer);
    /// - it meets none of VictiDE's dialogs of another client
    ///   (`input::exclusive::dialog_layer`): what is over a password
    ///   dialog is the dialog's or limen's.
    ///
    /// Whichever cursor is drawn, it is cut to the output inside the band
    /// while the band is drawn (`render::frame::crop_cursor`).
    pub(crate) fn cursor_surface_allowed(
        &self,
        surface: &WlSurface,
        origin: smithay::utils::Point<i32, smithay::utils::Logical>,
    ) -> bool {
        use smithay::reexports::wayland_server::Resource;
        if !surface.is_alive() {
            return false;
        }
        let focus_client = self
            .input
            .pointer_focus
            .as_ref()
            .is_some_and(|f| f.id().same_client_as(&surface.id()));
        if self.scene.lock.is_locked() && !focus_client {
            return false;
        }
        let size = crate::scene::tree::surface_size(surface);
        if size.w > MAX_CURSOR_SIDE || size.h > MAX_CURSOR_SIDE {
            return false;
        }
        let rect = [
            f64::from(origin.x),
            f64::from(origin.y),
            f64::from(size.w),
            f64::from(size.h),
        ];
        let over_dialog = self.scene.layers().any(|l| {
            l.mapped
                && !l.hidden
                && crate::input::exclusive::dialog_layer(l)
                && !l.surface.wl_surface().id().same_client_as(&surface.id())
                && crate::output::overlap(rect, self.scene.layer_geometry(l)) > 0.0
        });
        !over_dialog
    }

    /// The cursor as the screen shows it with the pointer at `pointer`
    /// (global logical coordinates, or a captured window's own) on an
    /// output of `scale`: the client's cursor surface (its hotspot at the
    /// pointer), a theme shape, or nothing when hidden. Used by the frames
    /// and by captures, which paint the same picture.
    pub(crate) fn cursor_draw(&mut self, pointer: [f64; 2], scale: f64) -> Option<CursorDraw> {
        // A client's cursor surface only where `cursor_surface_allowed`
        // says; else the default arrow.
        let surface = self.clients.cursor.surface(pointer);
        let allowed = surface
            .as_ref()
            .is_some_and(|(surface, origin)| self.cursor_surface_allowed(surface, *origin));
        if let Some((surface, origin)) = surface.filter(|_| allowed) {
            // A buffer the GPU cannot take: the default arrow.
            if let Some(draw) =
                crate::render::frame::import_cursor_surface(&self.renderer, &surface, origin)
            {
                return Some(draw);
            }
        }
        self.clients
            .cursor
            .draw_named(&self.renderer, pointer, scale)
    }

    /// After a frame of `output`: answers the frame callbacks of what is
    /// drawn over the scene there (the cursor surface, the drag icon) and of
    /// layer surfaces' popups on it, and tells the cursor surface which
    /// output it is on.
    pub(crate) fn frame_done_clients(&mut self, output: &Output, time: Time<Monotonic>) {
        let pointer_output = self
            .scene
            .output_at((self.input.pointer[0], self.input.pointer[1]).into())
            .cloned();
        let here = pointer_output.as_ref() == Some(output);
        // Popups of layer surfaces (windows' popups get theirs with the
        // window).
        let layer_popups: Vec<WlSurface> = self
            .scene
            .layers()
            .filter(|l| &l.output == output)
            .flat_map(|l| {
                smithay::desktop::PopupManager::popups_for_surface(l.surface.wl_surface())
                    .map(|(p, _)| p.wl_surface().clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        for popup in layer_popups {
            smithay::desktop::utils::send_frames_surface_tree(
                &popup,
                output,
                time,
                None,
                |_, _| Some(output.clone()),
            );
        }
        if !here {
            return;
        }
        let dnd_icon = self.dnd_icon().map(|(icon, _)| icon);
        let cursor = self
            .clients
            .cursor
            .surface(self.input.pointer)
            .map(|(s, _)| s);
        for surface in dnd_icon.into_iter().chain(cursor) {
            super::surface::set_tree_outputs(
                &surface,
                std::slice::from_ref(output),
                self.scene.outputs(),
            );
            smithay::desktop::utils::send_frames_surface_tree(
                &surface,
                output,
                time,
                None,
                |_, _| Some(output.clone()),
            );
        }
    }

    /// The pointer moved: a drawn cursor or a drag icon needs a new frame,
    /// unless the cursor is on cursor planes, which follow it after the
    /// dispatch without one (`crate::cursor_plane`).
    ///
    /// Called once after a dispatch that moved the pointer, whatever the
    /// number of motions (`input::pointer`). The frame it asks for changes
    /// nothing under the pointer (the cursor and the shaders that read it
    /// take no input): it does not make the surface under the pointer due
    /// to be picked again.
    pub(crate) fn cursor_moved(&mut self) {
        let picked = self.input.repicked_generation == self.generation;
        // A client shader that reads the pointer is drawn again, at most
        // `materials::POINTER_RATE` times a second.
        if self.materials.pointer_shown() {
            self.material_pointer_moved();
        } else if self.materials.pointer_timer.is_none() {
            // None shown: one shown next sees the pointer where it is.
            self.materials.pointer_seen = None;
            self.materials.pointer_seen_at = None;
        }
        if (self.clients.selection.dnd_icon.is_some() || !self.cursor_plane_moved())
            && (self.clients.cursor.draw || self.clients.selection.dnd_icon.is_some())
        {
            self.mark_changed();
        }
        if picked {
            self.input.repicked_generation = self.generation;
        }
    }

    /// The pointer moved under client shaders that read it: they see it now
    /// if a step of `materials::POINTER_RATE` has passed since they last
    /// did, else at its end (one timer).
    pub(crate) fn material_pointer_moved(&mut self) {
        if self.materials.pointer_timer.is_some() {
            return;
        }
        let step = 1.0 / crate::protocol::materials::POINTER_RATE;
        let left = self
            .materials
            .pointer_seen_at
            .map_or(0.0, |t| step - t.elapsed().as_secs_f64());
        if left <= 0.0 {
            self.material_pointer_show();
            return;
        }
        let timer = self.loop_handle.insert_source(
            calloop::timer::Timer::from_duration(std::time::Duration::from_secs_f64(left)),
            |_, _, state| {
                crate::wakes::woke("material-pointer");
                state.materials.pointer_timer = None;
                state.material_pointer_show();
                calloop::timer::TimeoutAction::Drop
            },
        );
        match timer {
            Ok(token) => self.materials.pointer_timer = Some(token),
            Err(_) => self.material_pointer_show(),
        }
    }

    /// Client shaders see where the pointer is now (a frame is asked for
    /// them if it moved).
    fn material_pointer_show(&mut self) {
        if self.materials.pointer_seen == Some(self.input.pointer) {
            return;
        }
        let picked = self.input.repicked_generation == self.generation;
        self.materials.pointer_seen = Some(self.input.pointer);
        self.materials.pointer_seen_at = Some(std::time::Instant::now());
        self.mark_changed();
        if picked {
            self.input.repicked_generation = self.generation;
        }
    }

    /// Call after every dispatch: client disconnections may have taken the
    /// source of a selection with them.
    pub(crate) fn after_dispatch_clients(&mut self) {
        self.cursor_plane_after_dispatch();
        if self.take_disconnects() {
            self.refresh_selections();
            self.forget_what_went();
        }
        self.clear_selections_set_while_locked();
        // smithay calls `SeatHandler::focus_changed` only for a new focus,
        // not when the keyboard focus is unset (a window closing, the lock
        // before its surface is drawn): the hooks hear of that here.
        if self.input.keyboard_focus.is_none() && self.clients.focus_seen {
            let seat = self.seat.clone();
            self.selection_focus_changed(&seat, None);
            self.keyboard_focus_changed_ext(&seat, None);
        }
        self.clients.focus_seen = self.input.keyboard_focus.is_some();
        self.restore_keyboard_focus_after_grab();
    }

    /// After a client went: what limen or smithay keeps for a while (an
    /// activation token, the surface the bell last rang for) must not keep
    /// the client's surfaces. A surface held after its client went keeps
    /// its state, and with it a commit the window manager held that
    /// applied after the surface was cleaned up: its buffer, with the shm
    /// pool's fd and mapping.
    fn forget_what_went(&mut self) {
        let dh = self.display_handle.clone();
        let alive = |id: &smithay::reexports::wayland_server::backend::ClientId| {
            dh.backend_handle().get_client_data(id.clone()).is_ok()
        };
        self.activation_state.retain_tokens(|_, data| {
            data.client_id.as_ref().is_none_or(alive)
                && data
                    .surface
                    .as_ref()
                    .is_none_or(smithay::reexports::wayland_server::Resource::is_alive)
        });
        if self
            .clients
            .shell
            .last_bell
            .as_ref()
            .is_some_and(|s| !smithay::reexports::wayland_server::Resource::is_alive(s))
        {
            self.clients.shell.last_bell = None;
        }
    }

    /// A popup grab gives the keyboard to its popups and, when it ends, to
    /// the popup's root surface. For a client's popup that is the focused
    /// window; for a popup of the window manager's decoration or shell
    /// surface it is not what has focus, so once no grab holds the
    /// keyboard, it goes back to what the window manager focused.
    fn restore_keyboard_focus_after_grab(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.is_grabbed() {
            return;
        }
        let wanted = self
            .input
            .keyboard_focus
            .clone()
            .filter(smithay::reexports::wayland_server::Resource::is_alive);
        if keyboard.current_focus().map(|f| f.0) != wanted {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, wanted.map(Into::into), serial);
        }
    }
}
