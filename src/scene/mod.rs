//! The scene: what is shown on the output, in which order and where.
//!
//! The scene holds toplevel nodes in stacking order. A node's geometry is set
//! from outside, through [`Limen::set_window_geometry`](crate::Limen::set_window_geometry):
//! today by the temporary built-in placement in [`placement`], from the next
//! step on by the window manager through `limen_window_management_v1`.

pub mod node;
pub mod placement;
pub mod tree;

pub use node::{NodeId, ToplevelNode};
pub use tree::{Scene, SceneSurface};
