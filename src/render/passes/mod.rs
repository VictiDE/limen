//! The passes of a frame, in order: compose (with the backdrop blur and the
//! material pass between surfaces that have glass), then present.
//!
//! Every scissor and copy rectangle a pass records goes through [`checked`]
//! (or [`set_scissor`]): wgpu rejects a whole submission for one rectangle
//! that reaches outside its texture (a glass capture brought up
//! to date near an output's edge added repaint rectangles outside the
//! working image, and every such frame was dropped). Rectangles limen
//! computes itself must lie inside already; a debug build asserts it, a
//! release build clips them.

use super::damage::Rect;

pub mod backdrop;
pub mod compose;
pub mod material;
pub mod present;
pub mod sample;

/// `r` clipped to a texture of `size`; `None` if nothing of it is inside
/// (negative origins, rectangles beyond the texture, empty ones).
pub fn clip(r: &Rect, size: (u32, u32)) -> Option<Rect> {
    r.intersect(&Rect::of_size(size))
}

/// [`clip`] for a rectangle limen worked out itself, which should already
/// lie inside: a debug build (tests) fails loudly when it does not.
pub fn checked(r: &Rect, size: (u32, u32)) -> Option<Rect> {
    debug_assert!(
        r.is_empty() || Rect::of_size(size).contains(r),
        "a scissor or copy rectangle {r:?} reaches outside its {size:?} texture"
    );
    clip(r, size)
}

/// Sets `r` ([`checked`] against the target's `size`) as the scissor of
/// `pass`; false if nothing of it is inside (draw nothing then).
pub fn set_scissor(pass: &mut wgpu::RenderPass<'_>, r: &Rect, size: (u32, u32)) -> bool {
    match checked(r, size) {
        Some(c) => {
            pass.set_scissor_rect(c.x0 as u32, c.y0 as u32, c.width(), c.height());
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangles_are_clipped_to_the_texture() {
        let size = (100, 50);
        assert_eq!(
            clip(&Rect::new(-10, -5, 20, 10), size),
            Some(Rect::new(0, 0, 20, 10))
        );
        assert_eq!(
            clip(&Rect::new(90, 40, 120, 60), size),
            Some(Rect::new(90, 40, 100, 50))
        );
        assert_eq!(clip(&Rect::new(100, 0, 101, 1), size), None);
        assert_eq!(clip(&Rect::new(-3, 0, 0, 10), size), None);
        assert_eq!(clip(&Rect::new(5, 5, 5, 9), size), None);
        assert_eq!(
            checked(&Rect::new(0, 0, 100, 50), size),
            Some(Rect::of_size(size))
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "reaches outside")]
    fn a_rectangle_of_limen_s_own_outside_its_texture_is_a_bug() {
        let _ = checked(&Rect::new(-1, 0, 10, 10), (100, 50));
    }
}
