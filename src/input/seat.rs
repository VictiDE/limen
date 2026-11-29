//! wl_seat: keyboard and pointer objects. Their events come from the
//! backend through [`Limen::inject`](crate::Limen::inject).

use smithay::{
    delegate_seat,
    input::{Seat, SeatHandler, SeatState, pointer::CursorImageStatus},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
};

use crate::Limen;

impl SeatHandler for Limen {
    type KeyboardFocus = WlSurface;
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

    fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&WlSurface>) {}
}

delegate_seat!(Limen);
