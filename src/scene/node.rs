//! Nodes of the scene: windows (xdg toplevels with their decorations and
//! popups), the window manager's shell surfaces, views of windows, and
//! layer surfaces.
//!
//! Windows and shell surfaces are placed through [`NodeProps`]: targets set
//! by the window manager (or by the fallback placement) and the motion
//! towards them. Layer surfaces are arranged by the layer-shell rules.

use std::time::Duration;

use smithay::{
    desktop::{LayerSurface, Window},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, Rectangle, Size},
    wayland::{
        compositor::with_states,
        shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData},
    },
};

use crate::motion::{Animated, Motion, Tolerance, property};

/// Identifies a node (window, shell surface or layer surface) for as long as
/// the compositor lives; never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u64);

/// A rounded rectangle relative to a node's box: x, y, width, height, then
/// the radii top-left, top-right, bottom-right, bottom-left.
pub type ClipValue = [f64; 8];

/// Where a node is and where it is going.
#[derive(Debug, Clone)]
pub struct NodeProps {
    /// Top-left corner of the box, global logical coordinates.
    pub position: Animated<2>,
    /// The box size before scaling.
    pub size: Animated<2>,
    /// The box size the window manager asked for; 0 follows the content in
    /// that dimension.
    pub explicit_size: [i32; 2],
    pub scale: Animated<1>,
    pub opacity: Animated<1>,
    pub clip: Animated<8>,
    pub clip_enabled: bool,
    pub hidden: bool,
    /// The position is in direct mode (a drag).
    pub direct: bool,
    /// The group it is in (`limen_node_v1.set_group`): drawn at its own
    /// position plus the group's.
    pub group: Option<NodeId>,
    /// The output it is confined to (`limen_node_v1.set_output`): drawn
    /// and hit only inside that output's area (or usable area).
    pub confine: Option<Confine>,
}

/// Where a node may be drawn (`limen_node_v1.set_output`).
#[derive(Debug, Clone, PartialEq)]
pub struct Confine {
    pub output: smithay::output::Output,
    /// The usable area (what the bar and other exclusive zones leave)
    /// rather than the whole output.
    pub usable: bool,
}

impl Default for NodeProps {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeProps {
    /// A new node: no position or size yet (the first ones apply without
    /// motion), scale 1, opacity 1, no clip, shown, default motion.
    pub fn new() -> Self {
        Self {
            position: Animated::new(Tolerance::PIXELS),
            size: Animated::new(Tolerance::PIXELS),
            explicit_size: [0, 0],
            scale: Animated::with_value([1.0], Tolerance::FACTOR),
            opacity: Animated::with_value([1.0], Tolerance::FACTOR),
            clip: Animated::new(Tolerance::PIXELS),
            clip_enabled: false,
            hidden: false,
            direct: false,
            group: None,
            confine: None,
        }
    }

    /// Sets the motion of the selected properties for later target changes.
    pub fn set_motion(&mut self, properties: u32, motion: Motion) {
        if properties & property::POSITION != 0 {
            self.position.set_motion(motion);
        }
        if properties & property::SIZE != 0 {
            self.size.set_motion(motion);
        }
        if properties & property::SCALE != 0 {
            self.scale.set_motion(motion);
        }
        if properties & property::OPACITY != 0 {
            self.opacity.set_motion(motion);
        }
        if properties & property::CLIP != 0 {
            self.clip.set_motion(motion);
        }
    }

    /// Advances every motion to `now`; returns whether anything still moves.
    pub fn advance(&mut self, now: Duration) -> bool {
        // Not short-circuiting: every property advances.
        let moving = [
            if self.direct {
                false
            } else {
                self.position.advance(now)
            },
            self.size.advance(now),
            self.scale.advance(now),
            self.opacity.advance(now),
            self.clip.advance(now),
        ];
        moving.iter().any(|m| *m)
    }

    /// The properties as their motion has them at `time` (later than the
    /// last advance), or as they are now for `None` or when nothing moves.
    /// Springs and timed curves are solved in closed form, so sampling a
    /// time ahead equals advancing to it.
    pub fn at(&self, time: Option<Duration>) -> std::borrow::Cow<'_, NodeProps> {
        match time {
            Some(time) if self.is_moving() => {
                let mut sampled = self.clone();
                sampled.advance(time);
                std::borrow::Cow::Owned(sampled)
            }
            _ => std::borrow::Cow::Borrowed(self),
        }
    }

    pub fn is_moving(&self) -> bool {
        (!self.direct && self.position.is_moving())
            || self.size.is_moving()
            || self.scale.is_moving()
            || self.opacity.is_moving()
            || self.clip.is_moving()
    }

    /// Hides the node; motions under way jump to their targets.
    pub fn hide(&mut self) {
        self.hidden = true;
        self.finish_motions();
    }

    /// Motions under way jump to their targets.
    pub fn finish_motions(&mut self) {
        if !self.direct {
            self.position.finish();
        }
        self.size.finish();
        self.scale.finish();
        self.opacity.finish();
        self.clip.finish();
    }

    /// The box size for content of `content` size: the explicit size where
    /// one is set, else the content's.
    pub fn box_target(&self, content: Size<i32, Logical>) -> [f64; 2] {
        let pick = |explicit: i32, content: i32| {
            if explicit > 0 { explicit } else { content }
        };
        [
            f64::from(pick(self.explicit_size[0], content.w)),
            f64::from(pick(self.explicit_size[1], content.h)),
        ]
    }

    /// Updates the box target after the content size or the explicit size
    /// changed.
    pub fn retarget_size(&mut self, content: Size<i32, Logical>, now: Duration) {
        let target = self.box_target(content);
        if target[0] <= 0.0 || target[1] <= 0.0 {
            return;
        }
        self.size.set_target(target, now);
    }

    /// Sets or removes the clip. Enabling a clip applies its first value
    /// without motion; removing it is immediate.
    pub fn set_clip(&mut self, clip: Option<ClipValue>, now: Duration) {
        match clip {
            None => self.clip_enabled = false,
            Some(value) if !self.clip_enabled => {
                self.clip.set_value(value, now);
                self.clip.jump(value);
                self.clip_enabled = true;
            }
            Some(value) => self.clip.set_target(value, now),
        }
    }

    /// Where the box is drawn now: top-left corner, size before scaling.
    pub fn current_box(&self, content: Size<i32, Logical>) -> ([f64; 2], [f64; 2]) {
        let position = self.position.value();
        let size = if self.size.is_initialized() {
            self.size.value()
        } else {
            [f64::from(content.w), f64::from(content.h)]
        };
        (position, size)
    }
}

/// How a window got its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Not placed yet: not shown.
    None,
    /// By limen's own fallback placement (`--fallback-placement`).
    Fallback,
    /// By a window manager.
    Wm,
}

/// A surface of the window manager attached to a window.
#[derive(Debug, Clone)]
pub struct Decoration {
    pub id: u64,
    pub surface: WlSurface,
    /// Drawn above the window content (else below).
    pub above: bool,
    /// Relative to the top-left corner of the window's content, unscaled.
    pub offset: Point<i32, Logical>,
}

/// An xdg toplevel and where it is.
#[derive(Debug)]
pub struct ToplevelNode {
    pub id: NodeId,
    /// Unique, never reused; announced to the window manager.
    pub identifier: String,
    /// smithay's window wrapper: bounding box, window geometry, popups,
    /// frame callbacks and presentation feedback for the whole surface tree.
    pub window: Window,
    pub props: NodeProps,
    pub placement: Placement,
    /// The toplevel has made its initial commit.
    pub initial_commit: bool,
    /// The toplevel has committed a buffer.
    pub mapped: bool,
    /// It has been drawn since it mapped: it opened, and closes when it goes
    /// (window animations, `scene::effects`).
    pub opened: bool,
    /// The hooks whose effects apply to it (`limen_window_v1.set_effect_hooks`,
    /// the look's window rules as the window manager matches them): a mask
    /// of `effects::Hook::bit`, every hook until told otherwise.
    pub effect_hooks: u32,
    /// Shown because it is restored (`effect_transition`): the restore
    /// effect plays when it is shown, if before this time.
    pub restoring: Option<std::time::Duration>,
    /// The content size of the latest commit, applied or held back.
    pub latest_size: Option<Size<i32, Logical>>,
    /// The window manager's serial of the proposal the latest commit with a
    /// buffer answered (`limen_window_v1.dimensions`), 0 for none; kept
    /// through commits of the same size that answer nothing new.
    pub dimensions_serial: u32,
    /// The last size asked of the client, if any.
    pub proposed_size: Option<Size<i32, Logical>>,
    /// What the client said about decorations (`limen_window_v1.decoration_hint`).
    pub decoration_hint: u32,
    /// Who draws decorations, as the window manager last said
    /// (`limen_window_v1.decoration_mode`).
    pub decoration_mode: Option<u32>,
    /// The window asks for attention: it asked to be activated without a
    /// token limen accepts, and has not had keyboard focus since.
    pub urgent: bool,
    /// Decorations, in creation order.
    pub decorations: Vec<Decoration>,
    /// The window manager's tag (`limen_window_v1.set_tag`), told to the
    /// next window manager.
    pub tag: Option<String>,
    /// The states the window manager last set (`limen_window_v1.set_states`),
    /// its minimized bit included: what taskbars are told
    /// (`protocol::toplevel_management`).
    pub wm_states: u32,
    /// The effects the window manager has drawn on it
    /// (`limen_window_effects_v1`, `scene::fx`).
    pub fx: super::fx::WindowFx,
    /// The window manager marked it secret (`limen_window_v1.set_secret`):
    /// its pixels never reach a screen colour sample
    /// (`protocol::screen_colour`).
    pub secret: bool,
}

impl ToplevelNode {
    pub fn toplevel(&self) -> &ToplevelSurface {
        self.window
            .toplevel()
            .expect("toplevel nodes hold Wayland windows")
    }

    pub fn wl_surface(&self) -> &WlSurface {
        self.toplevel().wl_surface()
    }

    pub fn app_id(&self) -> Option<String> {
        self.with_role_data(|data| data.app_id.clone())
    }

    pub fn title(&self) -> Option<String> {
        self.with_role_data(|data| data.title.clone())
    }

    /// The size of the window geometry the client has committed.
    pub fn committed_size(&self) -> Size<i32, Logical> {
        self.window.geometry().size
    }

    /// Where the window's content is placed now by its own position (a
    /// group's offset is not counted: `Scene::drawn_geometry`), before
    /// scaling, rounded to whole logical pixels.
    pub fn geometry(&self) -> Rectangle<i32, Logical> {
        let (position, size) = self.props.current_box(self.committed_size());
        Rectangle::new(
            (position[0].round() as i32, position[1].round() as i32).into(),
            (size[0].round() as i32, size[1].round() as i32).into(),
        )
    }

    /// Shown in frames: placed, mapped and not hidden.
    pub fn is_visible(&self) -> bool {
        self.placement != Placement::None && self.mapped && !self.props.hidden
    }

    fn with_role_data<T>(
        &self,
        f: impl FnOnce(&smithay::wayland::shell::xdg::XdgToplevelSurfaceRoleAttributes) -> Option<T>,
    ) -> Option<T> {
        with_states(self.wl_surface(), |states| {
            let data = states.data_map.get::<XdgToplevelSurfaceData>()?;
            f(&data.lock().unwrap())
        })
    }
}

/// A surface of the window manager placed on its own.
#[derive(Debug)]
pub struct ShellNode {
    pub id: NodeId,
    pub surface: WlSurface,
    pub props: NodeProps,
    /// The window manager has made its node.
    pub placed: bool,
    pub mapped: bool,
}

impl ShellNode {
    pub fn is_visible(&self) -> bool {
        self.placed && self.mapped && !self.props.hidden
    }
}

/// A window's content shown a second time (`limen_view_v1`): a node of its
/// own that draws the window's surface tree (not its decorations or
/// popups) and never takes input.
#[derive(Debug)]
pub struct ViewNode {
    pub id: NodeId,
    /// The window it shows.
    pub window: NodeId,
    pub props: NodeProps,
    /// The window manager has made its node.
    pub placed: bool,
}

/// A group of nodes (`limen_window_manager_v1.get_group`): a position
/// that is added to its members' own, with its own motion and direct
/// mode. Nothing is drawn of it and it is not in the stacking order.
#[derive(Debug)]
pub struct GroupNode {
    pub id: NodeId,
    /// Only the position counts.
    pub props: NodeProps,
}

/// A layer-shell surface.
#[derive(Debug)]
pub struct LayerNode {
    pub id: NodeId,
    pub surface: LayerSurface,
    /// The output it is on (the one the client asked for, else the
    /// primary output when it was made); it moves to another output only
    /// when its own goes away.
    pub output: smithay::output::Output,
    /// Where the layer-shell arrangement puts it, in output coordinates
    /// (`protocol::layer`).
    pub arranged: Point<i32, Logical>,
    /// Where the window manager put it instead of the arrangement.
    pub position_override: Option<Point<i32, Logical>>,
    /// Hidden by the window manager.
    pub hidden: bool,
    /// The initial configure has been sent.
    pub configured: bool,
    pub mapped: bool,
}
