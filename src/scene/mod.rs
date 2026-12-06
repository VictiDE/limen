//! The scene: what is shown on the outputs, in which order and where.
//!
//! - [`node`]: windows, shell surfaces and layer surfaces, and the animated
//!   placement properties of a node.
//! - [`tree`]: the stacking order, and the list of surfaces one frame draws.
//! - [`transaction`]: window-manager changes that apply together, with one
//!   frame.
//! - [`placement`]: the fallback column layout, used only with
//!   `--fallback-placement` while no window manager has placed a window.
//! - [`outputs`]: the outputs of the layout and where things are on them.
//! - [`lock`]: the session lock; while locked only lock surfaces are drawn.
//! - [`capture`]: a window's surfaces drawn alone, for screen capture.
//! - [`occlusion`]: windows covered everywhere by opaque surfaces.
//! - [`effects`]: window animations drawn through the user's shaders: when
//!   they run and what each frame draws.
//! - [`fx`]: effects the window manager has drawn on windows of any client
//!   (corners, shadow, blur, dim, colour, a shader).

pub mod capture;
pub mod effects;
pub mod fx;
pub mod lock;
pub mod node;
pub mod occlusion;
pub mod outputs;
pub mod placement;
pub mod transaction;
pub mod tree;

pub use node::{NodeId, NodeProps, Placement, ToplevelNode};
pub use tree::{NodeBox, Owner, Scene, SceneClip, SceneSurface};
