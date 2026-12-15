//! Which layer surface holds the keyboard exclusively, when several ask,
//! and the band limen draws while a program that is not VictiDE's holds the
//! keyboard.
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
//! the window manager, on an output that is not powered off, at least
//! [`MIN_SIDE`] logical pixels on each side, fully opaque as far as limen
//! can tell (no `wp_alpha_modifier_v1` alpha of zero), and its input region
//! holds at least [`MIN_SIDE`] × [`MIN_SIDE`] pixels of it: something the
//! person can see and point at. A transparent one-pixel surface that only
//! listens is refused. (Whether the pixels of a buffer are all transparent
//! is not read: a GPU buffer would have to be copied back for it on every
//! key.) A look's or a plugin's surface needs a grant besides: the person
//! pressed it or the shell summoned it just before (`input::rights`).
//!
//! **Which one.** Among those that may, by rank, then by creation (the newest
//! of a rank wins):
//!
//! 1. a **protected** surface first: one of a client the session launcher
//!    handed in (the window manager, the lock program: `protocol::launcher`),
//!    or one of VictiDE's own password dialogs: a namespace of
//!    [`PROTECTED_NAMESPACES`] (the polkit dialog, the network and
//!    Bluetooth dialog) on a connection the shell handed in as one of
//!    VictiDE's own scenes (`protocol::handing`). What a client is called,
//!    what it was started with and what its environment says count for
//!    nothing here: a program that names itself `scaena` and its surface
//!    `victi-polkit` is any other program. A client in limen's own process,
//!    as a test's, counts as VictiDE's scenes. The portal's consent dialog
//!    ([`PORTAL_NAMESPACE`]) is protected on a connection of the portal's
//!    process, which the session launcher started and handed in by its
//!    pidfd (`protocol::launcher`), and on no other. The shell names the scenes
//!    it starts and a scene's surfaces are named after it, so a look's
//!    part, which the shell names after the part it replaces, never has
//!    such a namespace, and the shell hands a look's scenes in as a look's;
//! 2. then the overlay layer before the top layer;
//! 3. then the newest.
//!
//! So a protected dialog that is open keeps the keyboard whatever is made
//! after it, and a surface on the top layer never takes it from one on the
//! overlay layer.
//!
//! The portal's consent dialogs are not protected: the portal is started
//! by D-Bus, not handed in, and a program that runs the portal's file with
//! scenes of its own could not be told from it. They are ranked and drawn
//! as any other program's surfaces.
//!
//! **The band.** While a surface of a program that is not VictiDE's own
//! (`crate::state::ClientState::own`) has the keyboard by anything but a
//! window (an exclusive layer surface, a layer surface the window manager
//! focused, a popup grab of a layer surface's popups, a look's or a
//! plugin's popup grab of a window's popups: `input::rights`) and
//! is not a protected one, limen draws a band of [`SIGN_COLOUR`] along every
//! edge of every output, over everything, the cursor included: what is
//! typed goes to another program than VictiDE's, a look's part or a
//! launcher of the person's own, whichever screen the person looks at.
//! Nothing a client draws covers it (a client's cursor that would is drawn
//! as limen's arrow, `protocol::clients`), and nothing a client says takes
//! it away while it holds the keyboard; a surface that draws a password
//! prompt like VictiDE's own shows it. VictiDE's own scenes (its launcher,
//! its session menu) do not, and neither do the scenes of a look the shell
//! runs from the system's looks folder, which it hands in as such
//! (`protocol::handing::ROLE_SYSTEM_LOOK`: VictiDE's built-in looks,
//! installed by its package where only root writes): they are VictiDE's
//! own for the band, and a look's for everything else. A look the person
//! installed, a plugin's program and a shell look show it, wherever they
//! are installed.

use smithay::{
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Rectangle},
    wayland::{
        compositor::{RectangleKind, RegionAttributes, with_states},
        shell::wlr_layer::{KeyboardInteractivity, Layer},
    },
};

use crate::{Limen, scene::node::LayerNode, state::ClientState};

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

/// The namespace of the portal's consent dialog (its picker): protected on
/// a connection of the portal's process (`protocol::launcher`) alone.
pub const PORTAL_NAMESPACE: &str = "victi-portal";

/// The most rectangles of an input region that are added up. A region of
/// more is large enough only if it is so by those already (`region_holds`:
/// a scene with a rectangle for every control has many more, all added).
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

/// Whether `region` inside `bounds` (surface-local) holds at least `need`
/// logical pixels squared, each pixel counted once. `None`: no input region
/// was set, the whole surface takes input.
///
/// The rectangles are added and taken away in order, at most
/// [`MAX_REGION_RECTS`] of them and four times as many pieces: the work is
/// bounded whatever a client sends. Once nothing more is taken away, what
/// is added only grows the region, so it holds `need` as soon as the
/// rectangles so far do; a surface with a rectangle for each of several
/// hundred controls is not measured to its end. One that is not large
/// enough within the bound, or takes something away past it, is not.
pub fn region_holds(
    region: Option<&RegionAttributes>,
    bounds: Rectangle<i32, Logical>,
    need: i64,
) -> bool {
    let Some(region) = region else {
        return region_area(None, bounds) >= need;
    };
    let area = |pieces: &[Rectangle<i32, Logical>]| -> i64 {
        pieces
            .iter()
            .map(|p| i64::from(p.size.w) * i64::from(p.size.h))
            .sum()
    };
    // After the last rectangle taken away the region only grows.
    let grows_from = region
        .rects
        .iter()
        .rposition(|(kind, _)| matches!(kind, RectangleKind::Subtract))
        .map_or(0, |i| i + 1);
    // Disjoint pieces of what the region holds so far.
    let mut pieces: Vec<Rectangle<i32, Logical>> = Vec::new();
    let mut held = 0;
    for (i, (kind, rect)) in region.rects.iter().enumerate() {
        if i >= MAX_REGION_RECTS {
            return false;
        }
        if let Some(rect) = rect.intersection(bounds) {
            match kind {
                RectangleKind::Add => {
                    let new = rect.subtract_rects(pieces.iter().copied());
                    held += area(&new);
                    pieces.extend(new);
                }
                RectangleKind::Subtract => {
                    pieces = pieces
                        .into_iter()
                        .flat_map(|p| p.subtract_rect(rect))
                        .collect();
                    held = area(&pieces);
                }
            }
        }
        if i + 1 >= grows_from && held >= need {
            return true;
        }
        if pieces.len() > MAX_REGION_RECTS * 4 {
            return false;
        }
    }
    held >= need
}

impl Limen {
    /// Whether a layer surface is protected (see the module documentation).
    pub(crate) fn layer_protected(&self, layer: &LayerNode) -> bool {
        layer_protected(layer)
    }

    /// Why a layer surface that asks for the keyboard exclusively may not
    /// have it, whoever made it (see the module documentation). `None` for
    /// one that does not ask, or may.
    pub(crate) fn exclusive_unfit(&self, layer: &LayerNode) -> Option<&'static str> {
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
        if self.power.is_off(&layer.output) {
            return Some("its output is off");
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
        if !region_holds(region.as_ref(), bounds, i64::from(MIN_SIDE * MIN_SIDE)) {
            return Some("its input region is smaller than 32 x 32");
        }
        None
    }

    /// Why a layer surface that asks for the keyboard exclusively does not
    /// have it, if it may not: [`Limen::exclusive_unfit`], or a look's or a
    /// plugin's surface the person did not just press or open
    /// (`input::rights`).
    pub(crate) fn exclusive_refused(&self, layer: &LayerNode) -> Option<&'static str> {
        if let Some(why) = self.exclusive_unfit(layer) {
            return Some(why);
        }
        let asks = matches!(layer.surface.layer(), Layer::Top | Layer::Overlay)
            && layer.surface.cached_state().keyboard_interactivity
                == KeyboardInteractivity::Exclusive;
        let surface = layer.surface.wl_surface();
        if asks && crate::input::rights::held(surface) && !self.rights.granted(surface) {
            return Some("a look's or a plugin's, and the person did not just press or open it");
        }
        None
    }

    /// Whether limen draws the band now (see the module documentation):
    /// the keyboard is on a surface of a program that is not VictiDE's
    /// own, by anything but a window, and not on a protected surface.
    pub fn keyboard_sign(&self) -> bool {
        if self.scene.lock.is_locked() {
            return false;
        }
        let Some(focus) = self
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .map(|f| f.0)
            .filter(|s| s.is_alive())
        else {
            return false;
        };
        if crate::input::rights::own(&focus) || crate::input::rights::system_look(&focus) {
            return false;
        }
        let root = crate::input::rights::keyboard_root(&focus);
        // A look's or a plugin's popup grab, of a window's popups too.
        if root != focus
            && self.rights.grab_root() == Some(&root)
            && crate::input::rights::held(&focus)
        {
            return true;
        }
        let Some(layer) = self
            .scene
            .layer_for_surface(&root)
            .and_then(|id| self.scene.layer(id))
        else {
            // A window, the window manager's own surfaces, a lock surface.
            return false;
        };
        !layer_protected(layer)
    }

    /// The sign's bands on `output`, in global logical coordinates, with
    /// their colour (`Renderer::signs`); none when it is not drawn. Every
    /// output shows it while it is drawn.
    pub(crate) fn keyboard_sign_bands(
        &self,
        output: &smithay::output::Output,
    ) -> Vec<([f64; 4], [f32; 3])> {
        if !self.keyboard_sign() {
            return Vec::new();
        }
        sign_bands(crate::output::logical_area(output))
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

/// The band's four rectangles along the edges of `area` (an output's, in
/// global logical coordinates), with their colour.
pub fn sign_bands(area: Rectangle<i32, Logical>) -> Vec<([f64; 4], [f32; 3])> {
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

/// Whether a layer surface is protected (see the module documentation):
/// of a client the launcher handed in, or one of VictiDE's dialogs.
pub(crate) fn layer_protected(layer: &LayerNode) -> bool {
    let surface = layer.surface.wl_surface();
    let trusted = surface
        .client()
        .and_then(|c| c.get_data::<ClientState>().map(|d| d.trusted))
        .unwrap_or(false);
    trusted || dialog_layer(layer)
}

/// Whether a layer surface is one of VictiDE's dialogs, which limen draws
/// over every other layer surface (`scene::tree`'s `visible_surfaces`): a
/// namespace of [`PROTECTED_NAMESPACES`] on a connection the shell handed
/// in as VictiDE's own. A client the launcher handed in is not raised so:
/// the window manager's own layer surfaces stay where their layer puts
/// them.
pub(crate) fn dialog_layer(layer: &LayerNode) -> bool {
    let surface = layer.surface.wl_surface();
    let (scene, portal) = surface
        .client()
        .and_then(|c| {
            c.get_data::<ClientState>().map(|d| {
                (
                    d.handed == crate::protocol::handing::Handed::Own
                        || d.program == crate::input::program::Program::Limen,
                    d.portal,
                )
            })
        })
        .unwrap_or((false, false));
    protected_layer_of(layer.surface.namespace(), scene)
        || (portal && layer.surface.namespace() == PORTAL_NAMESPACE)
}

/// Whether a surface of `namespace` is one of VictiDE's dialogs, on a
/// connection that is (`own`) or is not VictiDE's own scenes'.
pub fn protected_layer_of(namespace: &str, own: bool) -> bool {
    own && protected_namespace(namespace)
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
        // Only on a connection the shell handed in as VictiDE's own:
        // whatever program asks, by its name, is nobody's.
        assert!(protected_layer_of("victi-polkit", true));
        assert!(!protected_layer_of("victi-polkit", false));
        assert!(!protected_layer_of("victi-portal", true));
        for ns in [
            "victi-polkitx",
            "victi-bar-DP-1",
            "victi-bar-DP-1.victi-polkit",
            "victi-launcher",
            "",
            "polkit",
        ] {
            assert!(!protected_namespace(ns), "{ns}");
            assert!(!protected_layer_of(ns, true), "{ns}");
        }
    }

    /// The band runs along the four edges of an output, wherever the
    /// output is, and covers nothing else.
    #[test]
    fn the_band_runs_along_every_edge_of_an_output() {
        let bands = sign_bands(Rectangle::new((1280, 0).into(), (1920, 1080).into()));
        let rects: Vec<[f64; 4]> = bands.iter().map(|(r, _)| *r).collect();
        assert_eq!(
            rects,
            [
                [1280.0, 0.0, 1920.0, 4.0],
                [1280.0, 1076.0, 1920.0, 4.0],
                [1280.0, 4.0, 4.0, 1072.0],
                [3196.0, 4.0, 4.0, 1072.0],
            ]
        );
        assert!(bands.iter().all(|(_, c)| *c == SIGN_COLOUR));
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

    #[test]
    fn an_input_region_of_many_rectangles_is_large_enough_by_its_first() {
        use RectangleKind::{Add, Subtract};
        let bounds = Rectangle::from_size((2000, 1000).into());
        let need = i64::from(MIN_SIDE * MIN_SIDE);
        // As the area says, for the few.
        assert!(region_holds(None, bounds, need));
        assert!(!region_holds(Some(&region(&[])), bounds, need));
        assert!(region_holds(
            Some(&region(&[(Add, (0, 0, 32, 32))])),
            bounds,
            need
        ));
        assert!(!region_holds(
            Some(&region(&[(Add, (0, 0, 32, 31))])),
            bounds,
            need
        ));
        // A rectangle for each of six hundred controls, all added: large
        // enough by the first of them.
        let controls: Vec<_> = (0..600)
            .map(|i| (Add, ((i % 40) * 50, (i / 40) * 50, 40, 40)))
            .collect();
        assert!(region_holds(Some(&region(&controls)), bounds, need));
        // Six hundred pixels apart: never enough, however many.
        let dots: Vec<_> = (0..600)
            .map(|i| (Add, ((i % 40) * 3, (i / 40) * 3, 1, 1)))
            .collect();
        assert!(!region_holds(Some(&region(&dots)), bounds, need));
        // What is taken away later counts: a large rectangle added first
        // and taken away at the end holds nothing, within the bound and
        // past it.
        let mut hollow = vec![(Add, (0, 0, 500, 500))];
        hollow.extend((0..20).map(|i| (Add, (600 + i, 0, 1, 1))));
        hollow.push((Subtract, (0, 0, 500, 500)));
        assert!(!region_holds(Some(&region(&hollow)), bounds, need));
        let mut late = vec![(Add, (0, 0, 500, 500))];
        late.extend((0..400).map(|i| (Add, (600 + i, 0, 1, 1))));
        late.push((Subtract, (0, 0, 500, 500)));
        assert!(!region_holds(Some(&region(&late)), bounds, need));
        // Taken away first, added after: what is added counts.
        let after = region(&[
            (Add, (0, 0, 10, 10)),
            (Subtract, (0, 0, 10, 10)),
            (Add, (100, 100, 64, 64)),
        ]);
        assert!(region_holds(Some(&after), bounds, need));
    }
}
