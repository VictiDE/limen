//! Keyboard extensions: input methods (`zwp_text_input_v3` for programs,
//! `zwp_input_method_v2` for the input method, e.g. fcitx5),
//! `zwp_virtual_keyboard_v1`, and `zwp_keyboard_shortcuts_inhibit_v1`.
//!
//! - **Input methods.** smithay moves text-input state between the focused
//!   client and the input method: keyboard focus enters and leaves text
//!   inputs, `enable` activates the input method, its `commit_string`,
//!   `preedit_string` and `delete_surrounding_text` go to the focused text
//!   input, and its keyboard grab gets the keys before the client. The input
//!   method's candidate popups (`zwp_input_popup_surface_v2`) are tracked
//!   with smithay's popup manager and drawn with the window that has focus,
//!   next to the text cursor.
//! - **Virtual keyboard.** Keys from a virtual keyboard go to the focused
//!   client with the virtual keyboard's own keymap.
//! - **Shortcut inhibitors.** A client that asks (a remote desktop, a
//!   virtual machine) gets the window manager's key bindings while its
//!   surface has keyboard focus; an inhibitor is active from its creation.
//!   The bindings an inhibitor cannot take still trigger (`input::keyboard`),
//!   and [`Limen::toggle_shortcuts_inhibitor`] (the window manager's
//!   `limen_seat_v1.toggle_shortcuts_inhibitor`, revision 5) lets the
//!   focused surface's inhibitor go until it is toggled again (the user's
//!   way out of such a window). A release belongs to the surface: it lasts
//!   across focus changes, a new inhibitor of the surface and a new window
//!   manager, until toggled again or the surface is gone.
//!
//! The input method and virtual keyboard can read and type into every
//! window: sandboxed clients do not see them (`security::is_restricted`).
//!
//! While the session is locked (conservatively, also against an on-screen
//! keyboard the lock might want): the lock surface's text inputs have no
//! focus, so no input method is activated for it and nothing is committed
//! into it; keys and modifiers of virtual keyboards are dropped; shortcut
//! inhibitors are inactive (only the bindings that work at the lock screen
//! trigger then, `input::keyboard`).
//! Shortcut inhibitors are active only while their surface has keyboard
//! focus, and never for a sandboxed client.

use smithay::{
    delegate_keyboard_shortcuts_inhibit, delegate_text_input_manager,
    desktop::{PopupKind, PopupManager},
    input::Seat,
    reexports::{
        wayland_protocols_misc::zwp_input_method_v2::server::{
            zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
            zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
            zwp_input_method_v2::{self, ZwpInputMethodV2},
            zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2,
        },
        wayland_protocols_misc::zwp_virtual_keyboard_v1::server::{
            zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
            zwp_virtual_keyboard_v1::{self, ZwpVirtualKeyboardV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Rectangle},
    wayland::{
        input_method::{
            InputMethodHandler, InputMethodKeyboardUserData, InputMethodManagerGlobalData,
            InputMethodManagerState, InputMethodPopupSurfaceUserData, InputMethodUserData,
            PopupSurface,
        },
        keyboard_shortcuts_inhibit::{
            KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState,
            KeyboardShortcutsInhibitor, KeyboardShortcutsInhibitorSeat,
        },
        text_input::{TextInputManagerState, TextInputSeat},
        virtual_keyboard::{
            VirtualKeyboardManagerGlobalData, VirtualKeyboardManagerState, VirtualKeyboardUserData,
        },
    },
};

use super::security::{is_restricted, may_see};
use crate::Limen;

/// The globals of this module.
#[derive(Debug)]
pub struct KeyboardGlobals {
    pub text_input: TextInputManagerState,
    pub input_method: InputMethodManagerState,
    pub virtual_keyboard: VirtualKeyboardManagerState,
    pub shortcuts_inhibit: KeyboardShortcutsInhibitState,
    /// The surface whose shortcut inhibitor is active.
    inhibiting: Option<WlSurface>,
    /// Surfaces whose inhibitor the user let go (`toggle_shortcuts_inhibitor`):
    /// not activated again by focus until toggled back.
    let_go: Vec<WlSurface>,
}

impl KeyboardGlobals {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            text_input: TextInputManagerState::new::<Limen>(dh),
            input_method: InputMethodManagerState::new::<Limen, _>(dh, |client| {
                may_see(client, "zwp_input_method_manager_v2")
            }),
            virtual_keyboard: VirtualKeyboardManagerState::new::<Limen, _>(dh, |client| {
                may_see(client, "zwp_virtual_keyboard_manager_v1")
            }),
            shortcuts_inhibit: KeyboardShortcutsInhibitState::new::<Limen>(dh),
            inhibiting: None,
            let_go: Vec::new(),
        }
    }
}

impl Limen {
    /// Keyboard focus moved (and the lock may have changed): inhibitors
    /// follow focus; while locked the input method gets no text input.
    pub(crate) fn keyboard_focus_changed_ext(
        &mut self,
        seat: &Seat<Self>,
        focused: Option<&WlSurface>,
    ) {
        let locked = self.scene.lock.is_locked();
        if locked {
            let text_input = seat.text_input();
            text_input.leave();
            text_input.set_focus(None);
        }
        // Never for a sandboxed client or a look's: it could
        // take every binding of the window manager away.
        let keyboard = &mut self.clients.keyboard;
        keyboard
            .let_go
            .retain(smithay::reexports::wayland_server::Resource::is_alive);
        let wanted = focused
            .filter(|_| !locked)
            .filter(|s| !surface_is_restricted(s))
            .filter(|s| !keyboard.let_go.contains(s))
            .cloned();
        let previous = self.clients.keyboard.inhibiting.take();
        if previous != wanted
            && let Some(old) = previous
                .as_ref()
                .and_then(|s| seat.keyboard_shortcuts_inhibitor_for_surface(s))
        {
            old.inactivate();
        }
        if let Some(surface) = &wanted
            && let Some(inhibitor) = seat.keyboard_shortcuts_inhibitor_for_surface(surface)
        {
            inhibitor.activate();
            self.clients.keyboard.inhibiting = Some(surface.clone());
        }
    }

    /// Forgets surfaces that are gone from what input remembers of them:
    /// the inhibitors released by the toggle, and the pointer's last
    /// surface (`InputState::pointer_focus`, `pointer_focus_at`). A handle
    /// of a destroyed surface keeps its state and buffers, and so its
    /// client's shm pools, alive.
    pub(crate) fn forget_dead_input_surfaces(&mut self) {
        use smithay::reexports::wayland_server::Resource;
        self.clients.keyboard.let_go.retain(Resource::is_alive);
        self.idle_forget_dead();
        if self
            .input
            .pointer_focus
            .as_ref()
            .is_some_and(|s| !s.is_alive())
        {
            self.input.pointer_focus = None;
        }
        if self
            .input
            .pointer_focus_at
            .as_ref()
            .is_some_and(|(s, _)| !s.is_alive())
        {
            self.input.pointer_focus_at = None;
        }
    }

    /// The user's way out of a window that takes every key: the focused
    /// surface's active shortcuts inhibitor lets go (and stays let go when
    /// the focus comes back), or one let go takes effect again. Nothing
    /// while locked (no inhibitor is active then) or when the focused
    /// surface has no inhibitor. Returns whether the surface inhibits now.
    pub fn toggle_shortcuts_inhibitor(&mut self) -> bool {
        if self.scene.lock.is_locked() {
            return false;
        }
        let Some(surface) = self.input.keyboard_focus.clone() else {
            return false;
        };
        let Some(inhibitor) = self.seat.keyboard_shortcuts_inhibitor_for_surface(&surface) else {
            return false;
        };
        let keyboard = &mut self.clients.keyboard;
        if inhibitor.is_active() {
            inhibitor.inactivate();
            keyboard.inhibiting = None;
            keyboard.let_go.push(surface);
            tracing::info!("a shortcuts inhibitor let go by the user");
            false
        } else {
            // Only one this toggle released comes back; one kept inactive
            // by policy (a sandboxed client's) stays so.
            if !keyboard.let_go.contains(&surface) || surface_is_restricted(&surface) {
                return false;
            }
            keyboard.let_go.retain(|s| s != &surface);
            inhibitor.activate();
            keyboard.inhibiting = Some(surface);
            true
        }
    }

    /// Whether the surface with keyboard focus inhibits the window
    /// manager's key bindings.
    pub fn shortcuts_inhibited(&self) -> bool {
        self.input.keyboard_focus.as_ref().is_some_and(|surface| {
            self.seat
                .keyboard_shortcuts_inhibitor_for_surface(surface)
                .is_some_and(|inhibitor| inhibitor.is_active())
        })
    }
}

/// The largest virtual-keyboard keymap limen takes.
const MAX_KEYMAP: u32 = 1 << 20;

/// A sealed memfd with the first `size` bytes of the client's keymap file.
fn copy_keymap(fd: &std::os::fd::OwnedFd, size: u32) -> Result<std::os::fd::OwnedFd, &'static str> {
    use rustix::fs::{MemfdFlags, SealFlags};
    if size == 0 || size > MAX_KEYMAP {
        return Err("the keymap is empty or larger than 1 MiB");
    }
    let mut bytes = vec![0u8; size as usize];
    let mut read = 0;
    while read < bytes.len() {
        match rustix::io::pread(fd, &mut bytes[read..], read as u64) {
            Ok(0) => return Err("the keymap is larger than its file"),
            Ok(n) => read += n,
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => return Err("the keymap cannot be read"),
        }
    }
    let copy = (|| -> std::io::Result<std::os::fd::OwnedFd> {
        let fd = rustix::fs::memfd_create(
            "limen-keymap",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        let mut file = std::fs::File::from(fd);
        std::io::Write::write_all(&mut file, &bytes)?;
        rustix::fs::fcntl_add_seals(
            &file,
            SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
        )?;
        Ok(file.into())
    })();
    copy.map_err(|_| "the keymap cannot be copied")
}

/// Whether the client of `surface` may never inhibit the window manager's
/// shortcuts: a sandboxed one, a look's part's or a plugin's
/// (`input::program`; a shell look's, a program's, may).
fn surface_is_restricted(surface: &WlSurface) -> bool {
    smithay::reexports::wayland_server::Resource::client(surface)
        .is_none_or(|c| is_restricted(&c) || super::security::is_withheld(&c))
}

impl InputMethodHandler for Limen {
    fn new_popup(&mut self, surface: PopupSurface) {
        if let Err(err) = self.popups.track_popup(PopupKind::from(surface)) {
            tracing::warn!("cannot track an input method popup: {err}");
        }
        self.mark_changed();
    }

    fn dismiss_popup(&mut self, surface: PopupSurface) {
        if let Some(parent) = surface.get_parent().map(|parent| parent.surface.clone()) {
            let _ = PopupManager::dismiss_popup(&parent, &PopupKind::from(surface));
        }
        self.mark_changed();
    }

    fn popup_repositioned(&mut self, _surface: PopupSurface) {
        self.mark_changed();
    }

    /// The parent's window geometry (relative to its surface), which the
    /// popup's text-cursor rectangle is relative to.
    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        self.scene
            .node_for_surface(parent)
            .and_then(|id| self.scene.node(id))
            .map(|node| node.window.geometry())
            .unwrap_or_default()
    }
}

impl KeyboardShortcutsInhibitHandler for Limen {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.clients.keyboard.shortcuts_inhibit
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        // Active while its surface has keyboard focus (and not locked); a
        // new inhibitor of a surface the user let go is let go too.
        if !self.scene.lock.is_locked()
            && !self
                .clients
                .keyboard
                .let_go
                .contains(inhibitor.wl_surface())
            && !surface_is_restricted(inhibitor.wl_surface())
            && self.input.keyboard_focus.as_ref() == Some(inhibitor.wl_surface())
        {
            inhibitor.activate();
            self.clients.keyboard.inhibiting = Some(inhibitor.wl_surface().clone());
        }
    }
}

delegate_text_input_manager!(Limen);
// The input method: smithay's, except that its keyboard grab is never
// granted while the session is locked (smithay installs
// it unconditionally, and it gets every key whether or not a text input is
// active). The grab object is made, so the input method's requests stay
// valid; it just never hears a key until the next grab after the unlock.
smithay::reexports::wayland_server::delegate_global_dispatch!(Limen: [
    ZwpInputMethodManagerV2: InputMethodManagerGlobalData
] => InputMethodManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [
    ZwpInputMethodManagerV2: ()
] => InputMethodManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [
    ZwpInputMethodKeyboardGrabV2: InputMethodKeyboardUserData<Limen>
] => InputMethodManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [
    ZwpInputPopupSurfaceV2: InputMethodPopupSurfaceUserData
] => InputMethodManagerState);

impl Dispatch<ZwpInputMethodV2, InputMethodUserData<Limen>> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &ZwpInputMethodV2,
        request: zwp_input_method_v2::Request,
        data: &InputMethodUserData<Limen>,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let grab = matches!(request, zwp_input_method_v2::Request::GrabKeyboard { .. });
        <InputMethodManagerState as Dispatch<
            ZwpInputMethodV2,
            InputMethodUserData<Limen>,
            Limen,
        >>::request(state, client, resource, request, data, dh, data_init);
        if grab
            && state.scene.lock.is_locked()
            && let Some(keyboard) = state.seat.get_keyboard()
        {
            tracing::warn!("an input method's keyboard grab while locked: not granted");
            keyboard.unset_grab(state);
        }
    }

    fn destroyed(
        state: &mut Self,
        client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &ZwpInputMethodV2,
        data: &InputMethodUserData<Limen>,
    ) {
        <InputMethodManagerState as Dispatch<
            ZwpInputMethodV2,
            InputMethodUserData<Limen>,
            Limen,
        >>::destroyed(state, client, resource, data);
    }
}
// The virtual keyboard: smithay's, except that its keys are dropped while
// the session is locked (smithay sends them straight to the focused
// surface, which is then the lock's).
smithay::reexports::wayland_server::delegate_global_dispatch!(Limen: [
    ZwpVirtualKeyboardManagerV1: VirtualKeyboardManagerGlobalData
] => VirtualKeyboardManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [
    ZwpVirtualKeyboardManagerV1: ()
] => VirtualKeyboardManagerState);

impl Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<Limen>> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &ZwpVirtualKeyboardV1,
        request: zwp_virtual_keyboard_v1::Request,
        data: &VirtualKeyboardUserData<Limen>,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        // smithay maps the keymap at the size the client claims: one larger
        // than the file (or a file the client shrinks meanwhile) faults
        // limen (SIGBUS), a size of 0 underflows. So
        // smithay gets a sealed copy limen made, of the size it was told.
        let request = match request {
            zwp_virtual_keyboard_v1::Request::Keymap { format, fd, size } => {
                match copy_keymap(&fd, size) {
                    Ok(fd) => zwp_virtual_keyboard_v1::Request::Keymap { format, fd, size },
                    Err(why) => {
                        smithay::reexports::wayland_server::Resource::post_error(
                            resource,
                            zwp_virtual_keyboard_v1::Error::NoKeymap,
                            why,
                        );
                        return;
                    }
                }
            }
            other => other,
        };
        if state.scene.lock.is_locked()
            && matches!(
                request,
                zwp_virtual_keyboard_v1::Request::Key { .. }
                    | zwp_virtual_keyboard_v1::Request::Modifiers { .. }
            )
        {
            tracing::debug!("virtual keyboard input while locked: dropped");
            return;
        }
        <VirtualKeyboardManagerState as Dispatch<
            ZwpVirtualKeyboardV1,
            VirtualKeyboardUserData<Limen>,
            Limen,
        >>::request(state, client, resource, request, data, dh, data_init);
    }

    fn destroyed(
        state: &mut Self,
        client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &ZwpVirtualKeyboardV1,
        data: &VirtualKeyboardUserData<Limen>,
    ) {
        <VirtualKeyboardManagerState as Dispatch<
            ZwpVirtualKeyboardV1,
            VirtualKeyboardUserData<Limen>,
            Limen,
        >>::destroyed(state, client, resource, data);
    }
}
delegate_keyboard_shortcuts_inhibit!(Limen);
