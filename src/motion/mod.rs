//! Motion: how node properties get to the targets the window manager sets.
//!
//! - [`spring`]: critically damped (or any) springs of unit mass, solved
//!   exactly, with velocity.
//! - [`timed`]: a duration along a CSS-style cubic Bézier.
//! - [`target`]: [`Animated`], a value with a target and the motion under
//!   way, which continues without a jump when the target changes, and the
//!   direct mode used for drags (freeze, set directly, hand back with a
//!   velocity).
//!
//! Time is a [`Duration`](std::time::Duration) since an arbitrary start,
//! given by the backend's clock; the headless backend's clock can be stepped
//! by tests.

pub mod spring;
pub mod target;
pub mod timed;

pub use spring::Spring;
pub use target::{Animated, Tolerance};
pub use timed::{CubicBezier, Timed};

/// How a property moves to a new target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Motion {
    Spring(Spring),
    Timed(Timed),
    /// No motion: target changes apply at once.
    Instant,
}

impl Default for Motion {
    fn default() -> Self {
        Motion::Spring(Spring::DEFAULT)
    }
}

/// The animated properties of a node, as a bitfield (the values of
/// `limen_node_v1.property`).
pub mod property {
    pub const POSITION: u32 = 1;
    pub const SIZE: u32 = 2;
    pub const SCALE: u32 = 4;
    pub const OPACITY: u32 = 8;
    pub const CLIP: u32 = 16;
    pub const ALL: u32 = POSITION | SIZE | SCALE | OPACITY | CLIP;
}
