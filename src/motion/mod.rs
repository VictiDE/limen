//! Motion: how node properties get to the targets the window manager sets.
//!
//! - [`spring`]: critically damped (or any) springs of unit mass, solved
//!   exactly, with velocity.
//! - [`timed`]: a duration along a CSS-style cubic Bézier.
//! - [`target`]: [`Animated`], a value with a target and the motion under
//!   way, which continues without a jump when the target changes, and the
//!   direct mode used for drags (freeze, set directly, hand back with a
//!   velocity).
//! - [`unseen`]: motion that shows nothing on any output ends.
//!
//! Time is a [`Duration`](std::time::Duration) since an arbitrary start,
//! given by the backend's clock; the headless backend's clock can be stepped
//! by tests.

pub mod spring;
pub mod target;
pub mod timed;
pub mod unseen;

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
    /// The motion new properties get: [`Spring::DEFAULT`] unless the
    /// settings changed it ([`set_default_motion`]).
    fn default() -> Self {
        DEFAULT_MOTION.with(|m| m.get())
    }
}

thread_local! {
    /// Per thread: the compositor runs on one thread (tests run one
    /// compositor per test thread).
    static DEFAULT_MOTION: std::cell::Cell<Motion> =
        const { std::cell::Cell::new(Motion::Spring(Spring::DEFAULT)) };
}

/// Sets the motion that properties get from now on (`[motion]` of the
/// settings).
pub fn set_default_motion(motion: Motion) {
    DEFAULT_MOTION.with(|m| m.set(motion));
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
