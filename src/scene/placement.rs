//! The fallback window placement, behind `--fallback-placement`.
//!
//! limen decides no window policy; the window manager does, through
//! `limen_window_management_v1`. Without a window manager, windows are not
//! shown. With `--fallback-placement`, windows that no window manager has
//! placed get an equal column of the primary output each, inside a margin; tests and
//! quick experiments use it.
//!
//! It is called from one place, `Limen::windows_changed`, and its result goes
//! through `Limen::set_window_geometry`.
//!
//! Keyboard focus follows the same rule while no window manager is bound:
//! the newest window has it, and a press on a window gives it to that one
//! ([`Limen::fallback_focus`]), so that programs can be typed into.

use smithay::utils::{Logical, Rectangle};

use super::{NodeId, Placement, Scene};
use crate::{Limen, input::FocusTarget};

impl Limen {
    /// Under `--fallback-placement` without a window manager: gives keyboard
    /// focus to `clicked`, or to the newest window if it is newer than the
    /// focused one (a new window takes focus) or no live window has it.
    pub(crate) fn fallback_focus(&mut self, clicked: Option<NodeId>) {
        if !self.fallback_placement || self.wm.is_bound() {
            return;
        }
        let target = match clicked {
            Some(id) => id,
            None => {
                let Some(newest) = self.scene.toplevels().map(|n| n.id).max() else {
                    return;
                };
                match self.input.wm_focus {
                    FocusTarget::Window(id) if self.scene.node(id).is_some() && id >= newest => {
                        return;
                    }
                    _ => newest,
                }
            }
        };
        if self.input.wm_focus == FocusTarget::Window(target) {
            return;
        }
        self.input.wm_focus = FocusTarget::Window(target);
        self.scene.place_top(target);
        self.refresh_keyboard_focus();
        self.mark_changed();
    }
}

/// Space around and between windows, in logical pixels.
pub const MARGIN: i32 = 32;

/// Splits `area`, minus [`MARGIN`] around and between, into `count` columns
/// of equal width (the last column takes the rounding remainder).
pub fn columns(area: Rectangle<i32, Logical>, count: usize) -> Vec<Rectangle<i32, Logical>> {
    if count == 0 {
        return Vec::new();
    }
    let n = count as i32;
    let inner_w = (area.size.w - 2 * MARGIN - (n - 1) * MARGIN).max(n);
    let inner_h = (area.size.h - 2 * MARGIN).max(1);
    let column_w = inner_w / n;
    (0..n)
        .map(|i| {
            let x = area.loc.x + MARGIN + i * (column_w + MARGIN);
            let w = if i == n - 1 {
                inner_w - column_w * (n - 1)
            } else {
                column_w
            };
            Rectangle::new((x, area.loc.y + MARGIN).into(), (w, inner_h).into())
        })
        .collect()
}

/// The geometry of every toplevel no window manager has placed, in creation
/// order, in the primary output's usable area.
pub fn arrange(scene: &Scene) -> Vec<(NodeId, Rectangle<i32, Logical>)> {
    let ids: Vec<NodeId> = scene
        .toplevels()
        .filter(|n| n.placement != Placement::Wm)
        .map(|n| n.id)
        .collect();
    let rects = columns(scene.usable_area(), ids.len());
    ids.into_iter().zip(rects).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn one_window_fills_the_output_inside_the_margin() {
        assert_eq!(
            columns(rect(0, 0, 1280, 720), 1),
            vec![rect(32, 32, 1216, 656)]
        );
    }

    #[test]
    fn two_windows_split_the_width() {
        assert_eq!(
            columns(rect(0, 0, 1280, 720), 2),
            vec![rect(32, 32, 592, 656), rect(656, 32, 592, 656)]
        );
    }

    #[test]
    fn remainder_goes_to_the_last_column() {
        let cols = columns(rect(0, 0, 1000, 500), 3);
        let total: i32 = cols.iter().map(|r| r.size.w).sum();
        assert_eq!(total, 1000 - 4 * MARGIN);
        assert_eq!(cols[2].loc.x + cols[2].size.w, 1000 - MARGIN);
    }

    #[test]
    fn no_windows() {
        assert!(columns(rect(0, 0, 1280, 720), 0).is_empty());
    }
}
