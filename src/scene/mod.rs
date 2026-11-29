//! The scene: what is shown on the output, in which order and where.
//!
//! - [`node`]: windows, shell surfaces and layer surfaces, and the animated
//!   placement properties of a node.
//! - [`tree`]: the stacking order, and the list of surfaces one frame draws.
//! - [`transaction`]: window-manager changes that apply together, with one
//!   frame.
//! - [`placement`]: the fallback column layout, used only with
//!   `--fallback-placement` while no window manager has placed a window.
//! - [`lock`]: the session lock; while locked only lock surfaces are drawn.
//! - [`capture`]: a window's surfaces drawn alone, for screen capture.

pub mod capture;
pub mod lock;
pub mod node;
pub mod placement;
pub mod transaction;
pub mod tree;

pub use node::{NodeId, NodeProps, Placement, ToplevelNode};
pub use tree::{NodeBox, Owner, Scene, SceneClip, SceneSurface};
