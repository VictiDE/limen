//! The passes of a frame, in order: compose (with the backdrop blur and the
//! material pass between surfaces that have glass), then present.

pub mod backdrop;
pub mod compose;
pub mod material;
pub mod present;
