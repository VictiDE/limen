//! What changed since the last frame.
//!
//! For now the answer is all or nothing: a frame is described by what it
//! would show (output size, background, and for every surface its buffer
//! contents, where it lands, which part of the buffer it shows, its opacity
//! and clip). If that
//! description equals the one of the last frame, nothing is painted. Per-region
//! damage (client damage, moved rectangles) is the next refinement and keeps
//! this interface: [`Damage::Full`] becomes a list of rectangles.

use smithay::utils::{Logical, Rectangle};

use super::{
    import::ImportedFrom,
    passes::{compose::QuadClip, material::GlassRegion},
};

/// One drawn surface, as far as damage is concerned.
#[derive(Debug, Clone, PartialEq)]
pub struct DrawnSurface {
    pub contents: ImportedFrom,
    /// x, y, width, height in output pixels.
    pub dst: [f32; 4],
    pub src: Rectangle<f64, Logical>,
    pub opacity: f32,
    pub clip: Option<QuadClip>,
    /// The glass drawn under the surface, if any, with the surface's
    /// opacity and clip applied. Glass reads what is behind it, so with
    /// per-region damage a change anywhere in a region's dependency area
    /// (see `passes::material`) must dirty the region.
    pub glass: Vec<GlassRegion>,
}

/// Everything a frame depends on.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameDescription {
    /// The working image's size (the output's frame, upright, and its
    /// margins).
    pub size: (u32, u32),
    /// The output's transform (`wl_output.transform` order).
    pub transform: u32,
    pub background: [f32; 4],
    pub surfaces: Vec<DrawnSurface>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// The frame would look exactly like the last one.
    None,
    /// Repaint everything.
    Full,
}

#[derive(Debug, Default)]
pub struct DamageTracker {
    last: Option<FrameDescription>,
}

impl DamageTracker {
    /// Compares `frame` with the last frame and remembers it.
    pub fn damage(&mut self, frame: FrameDescription) -> Damage {
        if self.last.as_ref() == Some(&frame) {
            Damage::None
        } else {
            self.last = Some(frame);
            Damage::Full
        }
    }

    /// Forgets the last frame, so the next one is painted in full (for
    /// example after a failed submission or a lost device).
    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(background: f32) -> FrameDescription {
        FrameDescription {
            size: (100, 100),
            transform: 0,
            background: [background, 0.0, 0.0, 1.0],
            surfaces: Vec::new(),
        }
    }

    #[test]
    fn unchanged_frame_has_no_damage() {
        let mut tracker = DamageTracker::default();
        assert_eq!(tracker.damage(frame(0.1)), Damage::Full);
        assert_eq!(tracker.damage(frame(0.1)), Damage::None);
        assert_eq!(tracker.damage(frame(0.2)), Damage::Full);
        tracker.reset();
        assert_eq!(tracker.damage(frame(0.2)), Damage::Full);
    }
}
