//! Which layer surface holds the keyboard exclusively, when several ask.
//!
//! A layer surface on the top or overlay layer with exclusive keyboard
//! interactivity takes the keyboard from whatever the window manager
//! focuses. Any client that sees layer-shell may ask for it, so the choice
//! among them decides whether a password typed into VictiDE's own dialog
//! reaches that dialog. It used to be the most recently created surface,
//! whoever made it: a surface made after the polkit dialog (a scene
//! started again, a program started later) took every key typed into it.
//!
//! **Who may hold it.** A surface asks in vain, and the keyboard goes where
//! the window manager says, unless it is mapped with a buffer, not hidden by
//! the window manager, at least [`MIN_SIDE`] logical pixels on each side,
//! fully opaque as far as limen can tell (no `wp_alpha_modifier_v1` alpha of
//! zero), and its input region holds at least [`MIN_SIDE`] × [`MIN_SIDE`]
//! pixels of it: something the person can see and point at. A transparent
//! one-pixel surface that only listens is refused. (Whether the pixels of a
//! buffer are all transparent is not read: a GPU buffer would have to be
//! copied back for it on every key.)
//!
//! **Which one.** Among those that may, by rank, then by creation (the newest
//! of a rank wins):
//!
//! 1. a **protected** surface first: one of a client the session launcher
//!    handed in (the window manager, the lock program: `protocol::launcher`),
//!    one of VictiDE's own password dialogs: a namespace of
//!    [`PROTECTED_NAMESPACES`] (the polkit dialog, the network and
//!    Bluetooth dialog) on a client that is scaena running VictiDE's own
//!    scenes, or one of the portal's consent dialogs: the namespace
//!    [`PORTAL_NAMESPACE`] on a client that is `victi-portal`. The program
//!    is read once, when the client connected (`input::program`); a client
//!    in limen's own process, as a test's, counts as either. The shell names
//!    the scenes it starts and a scene's surfaces are named after it, so a
//!    look's part, which the shell names after the part it replaces, never
//!    has such a namespace, and a look's parts and their host never count as
//!    VictiDE's own scenes. Another program of the person's own could take
//!    the name, as it could take the keyboard by an input method: the rule
//!    keeps looks out, not the person's own programs;
//! 2. then the overlay layer before the top layer;
//! 3. then the newest.
//!
//! So a protected dialog that is open keeps the keyboard whatever is made
//! after it, and a surface on the top layer never takes it from one on the
//! overlay layer.
//!
//! **The sign.** While a surface that is not protected and not of
//! VictiDE's own programs (`input::program::Program::is_own`: not its own
//! scenes, not its portal) holds the keyboard so, limen draws a band of
//! [`SIGN_COLOUR`] along every edge of that surface's output, over
//! everything: what is typed goes to another program than VictiDE's, a
//! look's part or a launcher of the person's own. Nothing a client draws
//! covers it, and nothing a client says takes it away while it holds the
//! keyboard; a surface that draws a password prompt like VictiDE's own
//! shows it. VictiDE's own scenes (its launcher, its session menu) do not.

use smithay::{
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Rectangle},
    wayland::{
        compositor::{RectangleKind, RegionAttributes, with_states},
        shell::wlr_layer::{KeyboardInteractivity, Layer},
    },
};

use crate::{Limen, input::program::Program, scene::node::LayerNode, state::ClientState};

/// The sign's width, in logical pixels.
pub const SIGN_WIDTH: f64 = 4.0;

/// The sign's colour, linear (sRGB `#ffb000`, amber).
pub const SIGN_COLOUR: [f32; 3] = [1.0, 0.434, 0.0];

/// The least a surface that takes the keyboard exclusively measures on each
/// side, and the least its input region holds (as a square of that side),
/// in logical pixels.
pub const MIN_SIDE: i32 = 32;

/// The layer-shell namespaces of VictiDE's password dialogs (scaena names a
/// scene's surfaces `NAME` or `NAME.SURFACE` after the name the shell gives
/// the scene).
pub const PROTECTED_NAMESPACES: [&str; 2] = ["victi-polkit", "victi-netagent"];

/// The layer-shell namespace of the portal's consent dialogs (which screen
/// or window to share, `victi-portal`).
pub const PORTAL_NAMESPACE: &str = "victi-portal";

/// The most rectangles of an input region that are added up; a region of
/// more counts as too small (no dialog's needs so many).
const MAX_REGION_RECTS: usize = 256;

/// Whether `namespace` is one of [`PROTECTED_NAMESPACES`], alone or with a
/// surface's name after a dot.
pub fn protected_namespace(namespace: &str) -> bool {
    PROTECTED_NAMESPACES.iter().any(|p| {
        namespace
            .strip_prefix(p)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// Whether `namespace` is [`PORTAL_NAMESPACE`], alone or with a name after
/// a dot (not `victi-portal-inhibit`, its invisible idle holder).
pub fn portal_namespace(namespace: &str) -> bool {
    namespace
        .strip_prefix(PORTAL_NAMESPACE)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The area of `region` inside `bounds` (surface-local), in logical pixels
/// squared: its rectangles added and taken away in order, each pixel
/// counted once. `None`: no input region was set, the whole surface takes
/// input. Too many rectangles count as nothing.
pub fn region_area(region: Option<&RegionAttributes>, bounds: Rectangle<i32, Logical>) -> i64 {
    let Some(region) = region else {
        return i64::from(bounds.size.w.max(0)) * i64::from(bounds.size.h.max(0));
    };
    if region.rects.len() > MAX_REGION_RECTS {
        return 0;
    }
    // Disjoint pieces of what the region holds so far.
    let mut pieces: Vec<Rectangle<i32, Logical>> = Vec::new();
    for (kind, rect) in &region.rects {
        let Some(rect) = rect.intersection(bounds) else {
            continue;
        };
        match kind {
            RectangleKind::Add => {
                let new = rect.subtract_rects(pieces.iter().copied());
                pieces.extend(new);
            }
            RectangleKind::Subtract => {
                pieces = pieces
                    .into_iter()
                    .flat_map(|p| p.subtract_rect(rect))
                    .collect();
            }
        }
        if pieces.len() > MAX_REGION_RECTS * 4 {
            return 0;
        }
    }
    pieces
        .iter()
        .map(|p| i64::from(p.size.w) * i64::from(p.size.h))
        .sum()
}

/// What program the client of `surface` is (`input::program`): read when
/// it connected.
pub(crate) fn program_of(surface: &WlSurface) -> Program {
    surface
        .client()
        .and_then(|c| c.get_data::<ClientState>().map(|d| d.program))
        .unwrap_or_default()
}

impl Limen {
    /// Whether a layer surface is protected (see the module documentation).
    pub(crate) fn layer_protected(&self, layer: &LayerNode) -> bool {
        layer_protected(layer)
    }

    /// Why a layer surface that asks for the keyboard exclusively may not
    /// have it, if it may not (see the module documentation). `None` for one
    /// that does not ask.
    pub(crate) fn exclusive_refused(&self, layer: &LayerNode) -> Option<&'static str> {
        if !matches!(layer.surface.layer(), Layer::Top | Layer::Overlay)
            || layer.surface.cached_state().keyboard_interactivity
                != KeyboardInteractivity::Exclusive
        {
            return None;
        }
        if !layer.mapped {
            return Some("not mapped");
        }
        if layer.hidden {
            return Some("hidden");
        }
        let surface = layer.surface.wl_surface();
        let size = crate::scene::tree::surface_size(surface);
        if size.w < MIN_SIDE || size.h < MIN_SIDE {
            return Some("smaller than 32 x 32");
        }
        let (alpha, region) = with_states(surface, |states| {
            let alpha = crate::protocol::surface::alpha_multiplier(states);
            let region = states
                .cached_state
                .get::<smithay::wayland::compositor::SurfaceAttributes>()
                .current()
                .input_region
                .clone();
            (alpha, region)
        });
        if alpha <= 0.0 {
            return Some("fully transparent");
        }
        let bounds = Rectangle::from_size(size);
        if region_area(region.as_ref(), bounds) < i64::from(MIN_SIDE * MIN_SIDE) {
            return Some("its input region is smaller than 32 x 32");
        }
        None
    }

    /// The output on which limen draws the sign (see the module
    /// documentation), if it draws one.
    pub(crate) fn keyboard_sign(&self) -> Option<smithay::output::Output> {
        let holder = self.exclusive_keyboard_layer()?;
        let layer = self
            .scene
            .layers()
            .find(|l| *l.surface.wl_surface() == holder)?;
        let own = program_of(&holder).is_own();
        (!own && !layer_protected(layer)).then(|| layer.output.clone())
    }

    /// The sign's bands on `output`, in global logical coordinates, with
    /// their colour (`Renderer::signs`); none when it is not drawn there.
    pub(crate) fn keyboard_sign_bands(
        &self,
        output: &smithay::output::Output,
    ) -> Vec<([f64; 4], [f32; 3])> {
        if self.scene.lock.is_locked() || self.keyboard_sign().as_ref() != Some(output) {
            return Vec::new();
        }
        let area = crate::output::logical_area(output);
        let (x, y) = (f64::from(area.loc.x), f64::from(area.loc.y));
        let (w, h) = (f64::from(area.size.w), f64::from(area.size.h));
        let b = SIGN_WIDTH.min(w / 2.0).min(h / 2.0);
        [
            [x, y, w, b],
            [x, y + h - b, w, b],
            [x, y + b, b, h - 2.0 * b],
            [x + w - b, y + b, b, h - 2.0 * b],
        ]
        .into_iter()
        .map(|r| (r, SIGN_COLOUR))
        .collect()
    }

    /// The layer surface that holds the keyboard exclusively now, if one
    /// does: while there is one, it has the keyboard, whatever the window
    /// manager focuses and whatever grabs (see the module documentation for
    /// which one, of several).
    pub(crate) fn exclusive_keyboard_layer(&self) -> Option<WlSurface> {
        self.scene
            .layers()
            .enumerate()
            .filter(|(_, l)| {
                matches!(l.surface.layer(), Layer::Top | Layer::Overlay)
                    && l.surface.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::Exclusive
                    && self.exclusive_refused(l).is_none()
            })
            .max_by_key(|(made, l)| {
                (
                    self.layer_protected(l),
                    l.surface.layer() == Layer::Overlay,
                    *made,
                )
            })
            .map(|(_, l)| l.surface.wl_surface().clone())
            .filter(|s| s.is_alive())
    }
}

/// Whether a layer surface is protected (see the module documentation):
/// of a client the launcher handed in, or of one of VictiDE's dialogs by
/// its namespace and its program.
pub(crate) fn layer_protected(layer: &LayerNode) -> bool {
    let surface = layer.surface.wl_surface();
    let trusted = surface
        .client()
        .and_then(|c| c.get_data::<ClientState>().map(|d| d.trusted))
        .unwrap_or(false);
    trusted || protected_layer_of(layer.surface.namespace(), program_of(surface))
}

/// Whether a layer surface is one of VictiDE's dialogs, which limen draws
/// over every other layer surface (`scene::tree`'s `visible_surfaces`): by
/// its namespace and its program, as [`protected_layer_of`] says. A client
/// the launcher handed in is not raised so: the window manager's own layer
/// surfaces stay where their layer puts them.
pub(crate) fn dialog_layer(layer: &LayerNode) -> bool {
    protected_layer_of(
        layer.surface.namespace(),
        program_of(layer.surface.wl_surface()),
    )
}

/// Whether a surface of `namespace`, made by `program`, is one of VictiDE's
/// dialogs: a password dialog by VictiDE's own scenes, a consent dialog by
/// its portal (a client in limen's own process, a test's, counts as either).
pub fn protected_layer_of(namespace: &str, program: Program) -> bool {
    let scene = matches!(program, Program::ShellScene | Program::Limen);
    let portal = matches!(program, Program::Portal | Program::Limen);
    (scene && protected_namespace(namespace)) || (portal && portal_namespace(namespace))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rectangle added or subtracted: x, y, width, height.
    type Part = (RectangleKind, (i32, i32, i32, i32));

    fn region(rects: &[Part]) -> RegionAttributes {
        RegionAttributes {
            rects: rects
                .iter()
                .map(|(k, (x, y, w, h))| (*k, Rectangle::new((*x, *y).into(), (*w, *h).into())))
                .collect(),
        }
    }

    #[test]
    fn only_the_dialogs_namespaces_are_protected() {
        for ns in [
            "victi-polkit",
            "victi-polkit.card",
            "victi-netagent",
            "victi-netagent.x",
        ] {
            assert!(protected_namespace(ns), "{ns}");
        }
        assert!(portal_namespace("victi-portal"));
        assert!(!portal_namespace("victi-portal-inhibit"));
        // By its program: a look's scene or host never, the portal only for
        // its own dialogs, VictiDE's scenes only for theirs.
        assert!(protected_layer_of("victi-polkit", Program::ShellScene));
        assert!(!protected_layer_of("victi-polkit", Program::Scene));
        assert!(!protected_layer_of("victi-polkit", Program::Portal));
        assert!(!protected_layer_of("victi-polkit", Program::Other));
        assert!(!protected_layer_of("victi-polkit", Program::Look));
        assert!(!protected_layer_of("victi-portal", Program::Look));
        assert!(protected_layer_of("victi-portal", Program::Portal));
        assert!(!protected_layer_of("victi-portal", Program::ShellScene));
        assert!(!protected_layer_of("victi-portal", Program::Scene));
        assert!(!protected_layer_of("victi-bar", Program::ShellScene));
        for ns in [
            "victi-polkitx",
            "victi-bar-DP-1",
            "victi-bar-DP-1.victi-polkit",
            "victi-launcher",
            "",
            "polkit",
        ] {
            assert!(!protected_namespace(ns), "{ns}");
        }
    }

    #[test]
    fn an_input_region_counts_each_pixel_once() {
        use RectangleKind::{Add, Subtract};
        let bounds = Rectangle::from_size((100, 100).into());
        // None set: the whole surface.
        assert_eq!(region_area(None, bounds), 10_000);
        // Empty.
        assert_eq!(region_area(Some(&region(&[])), bounds), 0);
        // One pixel, added a hundred times.
        let dots: Vec<_> = (0..100).map(|_| (Add, (5, 5, 1, 1))).collect();
        assert_eq!(region_area(Some(&region(&dots)), bounds), 1);
        // Two overlapping squares.
        assert_eq!(
            region_area(
                Some(&region(&[(Add, (0, 0, 40, 40)), (Add, (20, 20, 40, 40))])),
                bounds
            ),
            1600 + 1600 - 400
        );
        // A big rectangle with all but its middle pixel taken away.
        let hollow = region(&[
            (Add, (0, 0, 100, 100)),
            (Subtract, (0, 0, 100, 50)),
            (Subtract, (0, 51, 100, 49)),
            (Subtract, (0, 50, 50, 1)),
            (Subtract, (51, 50, 49, 1)),
        ]);
        assert_eq!(region_area(Some(&hollow), bounds), 1);
        // Outside the surface counts for nothing.
        assert_eq!(
            region_area(Some(&region(&[(Add, (-500, -500, 400, 400))])), bounds),
            0
        );
        assert_eq!(
            region_area(Some(&region(&[(Add, (90, 90, 400, 400))])), bounds),
            100
        );
        // Too many rectangles: nothing.
        let many: Vec<_> = (0..300).map(|i| (Add, (i % 100, 0, 1, 1))).collect();
        assert_eq!(region_area(Some(&region(&many)), bounds), 0);
    }
}
