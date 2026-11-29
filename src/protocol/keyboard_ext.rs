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
//!
//! The input method and virtual keyboard can read and type into every
//! window: sandboxed clients do not see them (`security::is_restricted`).

use smithay::{
    delegate_input_method_manager, delegate_keyboard_shortcuts_inhibit,
    delegate_text_input_manager, delegate_virtual_keyboard_manager,
    desktop::{PopupKind, PopupManager},
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    utils::{Logical, Rectangle},
    wayland::{
        input_method::{InputMethodHandler, InputMethodManagerState, PopupSurface},
        keyboard_shortcuts_inhibit::{
            KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState,
            KeyboardShortcutsInhibitor, KeyboardShortcutsInhibitorSeat,
        },
        text_input::TextInputManagerState,
        virtual_keyboard::VirtualKeyboardManagerState,
    },
};

use super::security::is_restricted;
use crate::Limen;

/// The globals of this module.
#[derive(Debug)]
pub struct KeyboardGlobals {
    pub text_input: TextInputManagerState,
    pub input_method: InputMethodManagerState,
    pub virtual_keyboard: VirtualKeyboardManagerState,
    pub shortcuts_inhibit: KeyboardShortcutsInhibitState,
}

impl KeyboardGlobals {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            text_input: TextInputManagerState::new::<Limen>(dh),
            input_method: InputMethodManagerState::new::<Limen, _>(dh, |client| {
                !is_restricted(client)
            }),
            virtual_keyboard: VirtualKeyboardManagerState::new::<Limen, _>(dh, |client| {
                !is_restricted(client)
            }),
            shortcuts_inhibit: KeyboardShortcutsInhibitState::new::<Limen>(dh),
        }
    }
}

impl Limen {
    /// Whether the surface with keyboard focus inhibits the window
    /// manager's key bindings.
    pub(crate) fn shortcuts_inhibited(&self) -> bool {
        self.input.keyboard_focus.as_ref().is_some_and(|surface| {
            self.seat
                .keyboard_shortcuts_inhibitor_for_surface(surface)
                .is_some_and(|inhibitor| inhibitor.is_active())
        })
    }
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
        inhibitor.activate();
    }
}

delegate_text_input_manager!(Limen);
delegate_input_method_manager!(Limen);
delegate_virtual_keyboard_manager!(Limen);
delegate_keyboard_shortcuts_inhibit!(Limen);
