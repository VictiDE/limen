//! wl_seat: keyboard and pointer objects. Their events come from the
//! backend through [`Limen::inject`](crate::Limen::inject).

use smithay::{
    delegate_seat,
    input::{Seat, SeatHandler, SeatState, pointer::CursorImageStatus},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
};

use crate::Limen;

impl SeatHandler for Limen {
    // A newtype around the surface: the lock's keyboard check (`focus`).
    type KeyboardFocus = super::focus::KeyboardFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        // See `crate::cursor`.
        if self.clients.cursor.status != image {
            self.clients.cursor.status = image;
            self.cursor_moved();
        }
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&super::focus::KeyboardFocus>) {
        // The selections follow keyboard focus (`protocol::selection`);
        // inhibitors and the input method too (`protocol::keyboard_ext`).
        let focused = focused.map(|f| &f.0);
        self.selection_focus_changed(seat, focused);
        self.keyboard_focus_changed_ext(seat, focused);
    }
}

delegate_seat!(Limen);
