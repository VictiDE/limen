//! `wp_cursor_shape_manager_v1`: clients name a cursor shape instead of
//! drawing one. smithay checks that the client has pointer focus (the
//! serial of the last `wl_pointer.enter`) and hands the shape to
//! `SeatHandler::cursor_image` as `CursorImageStatus::Named`, the same path
//! as `wl_pointer.set_cursor`; `crate::cursor` turns it into a picture.
//!
//! Every client sees the global, on both sockets: the window manager's
//! decorations ask for resize shapes this way.

use smithay::{
    delegate_cursor_shape,
    reexports::wayland_server::DisplayHandle,
    wayland::{cursor_shape::CursorShapeManagerState, tablet_manager::TabletSeatHandler},
};

use crate::Limen;

/// Cursor shapes may name a tablet tool's cursor; there are no tablets yet.
impl TabletSeatHandler for Limen {}

pub fn new_global(dh: &DisplayHandle) -> CursorShapeManagerState {
    CursorShapeManagerState::new::<Limen>(dh)
}

delegate_cursor_shape!(Limen);
