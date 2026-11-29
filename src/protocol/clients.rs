//! The client-facing protocols that real applications need beyond the core
//! (surface extras, cursor, seat extensions, shell extras), kept together so
//! that `Limen` holds them in one field, and the per-frame work they need.

use smithay::{
    output::Output,
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    utils::{Monotonic, Time},
    wayland::cursor_shape::CursorShapeManagerState,
};

use super::surface::SurfaceGlobals;
use crate::{
    Limen,
    cursor::{CursorDraw, CursorState},
    scene::{Owner, SceneSurface, tree::plain_surface_tree},
};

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
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            scale: 1.0,
            draw_cursor: false,
            cursor_theme: None,
            cursor_size: None,
        }
    }
}

/// The state of the client protocols.
#[derive(Debug)]
pub struct ClientProtocols {
    pub surface: SurfaceGlobals,
    pub cursor_shape: CursorShapeManagerState,
    pub cursor: CursorState,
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
        }
    }
}

/// Sets an output's scale (fractional values become `Scale::Fractional`).
pub fn set_output_scale(output: &Output, scale: f64) {
    use smithay::output::Scale;
    let scale = if scale.fract() == 0.0 && scale >= 1.0 {
        Scale::Integer(scale as i32)
    } else {
        Scale::Fractional(scale)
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

    /// Adds what the frame draws over the scene (the cursor's surface) to
    /// `surfaces`, and returns the named cursor's quad, if the cursor is
    /// drawn.
    pub(crate) fn frame_overlays(
        &mut self,
        surfaces: &mut Vec<SceneSurface>,
        scale: f64,
    ) -> Option<CursorDraw> {
        let cursor = &mut self.clients.cursor;
        if !cursor.draw {
            return None;
        }
        let pointer = self.input.pointer;
        if let Some((surface, origin)) = cursor.surface(pointer) {
            surfaces.extend(plain_surface_tree(&surface, origin, Owner::Cursor));
            return None;
        }
        cursor.draw_named(&self.renderer, pointer, scale)
    }

    /// After a frame: tells every surface which output it is on and at what
    /// scale, and answers the frame callbacks of the cursor surface.
    pub(crate) fn frame_done_clients(&mut self, output: &Output, time: Time<Monotonic>) {
        for root in self.scene_roots() {
            super::surface::enter_output_tree(&root, output);
        }
        if let Some((surface, _)) = self.clients.cursor.surface(self.input.pointer) {
            super::surface::enter_output_tree(&surface, output);
            smithay::desktop::utils::send_frames_surface_tree(
                &surface,
                output,
                time,
                None,
                |_, _| Some(output.clone()),
            );
        }
    }

    /// The pointer moved: a drawn cursor needs a new frame.
    pub(crate) fn cursor_moved(&mut self) {
        if self.clients.cursor.draw {
            self.mark_changed();
        }
    }
}
