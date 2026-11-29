//! Which windows nothing of is seen: every surface of the window (content,
//! subsurfaces, popups) lies under opaque surfaces drawn above it. Such a
//! window gets frame callbacks about once a second, as a hidden one does
//! (`Limen::output_due`), so a client covered by a full-screen window or a
//! maximized one stops drawing frames nobody sees.
//!
//! The test is in global logical coordinates over the whole layout (a
//! window across two outputs counts as seen when either shows a pixel of
//! it; a window confined to an output (`limen_node_v1.set_output`) counts
//! only inside that output) and conservative: a cover counts only where a surface is opaque
//! (fully opaque opacity, alpha modifier included, inside its opaque region
//! or a buffer without alpha, inside a clip without its rounded corners),
//! shrunk to whole pixels, and a window counts as covered only where it is
//! covered to whole pixels around it.

use std::collections::HashSet;

use smithay::wayland::compositor::with_states;

use super::{NodeId, Owner, SceneSurface, tree::opaque_regions};
use crate::render::damage::{Rect, Region};

/// Where `s` hides what is below it, in global logical pixels (inside).
fn cover(s: &SceneSurface) -> Vec<Rect> {
    let alpha = with_states(&s.surface, crate::protocol::surface::alpha_multiplier);
    if s.opacity * alpha < 1.0 || s.logical_size[0] <= 0.0 || s.logical_size[1] <= 0.0 {
        return Vec::new();
    }
    let [x, y, w, h] = s.dst;
    let drawn = s.drawn();
    let (sx, sy) = (w / s.logical_size[0], h / s.logical_size[1]);
    let clip = s.clip.map(|c| {
        let [cx, cy, cw, ch] = c.rect;
        let r = c.radii.iter().copied().fold(0.0f64, f64::max);
        // Without the corners: the rectangle between them.
        [cx + r, cy + r, cx + cw - r, cy + ch - r]
    });
    opaque_regions(&s.surface)
        .iter()
        .filter_map(|r| {
            let mut b = [
                x + f64::from(r.loc.x) * sx,
                y + f64::from(r.loc.y) * sy,
                x + f64::from(r.loc.x + r.size.w) * sx,
                y + f64::from(r.loc.y + r.size.h) * sy,
            ];
            if let Some(c) = clip {
                b = [
                    b[0].max(c[0]),
                    b[1].max(c[1]),
                    b[2].min(c[2]),
                    b[3].min(c[3]),
                ];
            }
            // A confined surface hides nothing outside its bounds.
            b = [
                b[0].max(drawn[0]),
                b[1].max(drawn[1]),
                b[2].min(drawn[0] + drawn[2]),
                b[3].min(drawn[1] + drawn[3]),
            ];
            let rect = Rect::new(
                b[0].ceil() as i32,
                b[1].ceil() as i32,
                b[2].floor() as i32,
                b[3].floor() as i32,
            );
            (!rect.is_empty()).then_some(rect)
        })
        .collect()
}

/// The pixels `s` touches, in global logical pixels (outside); what its
/// confinement leaves of it.
fn touched(s: &SceneSurface) -> Rect {
    let [x, y, w, h] = s.drawn();
    Rect::new(
        x.floor() as i32,
        y.floor() as i32,
        (x + w).ceil() as i32,
        (y + h).ceil() as i32,
    )
}

/// The windows of `surfaces` (a frame's list, back to front) of which no
/// surface shows a pixel past the opaque surfaces above it.
pub fn occluded_windows(surfaces: &[SceneSurface]) -> HashSet<NodeId> {
    let mut covered = Region::new();
    let mut seen: HashSet<NodeId> = HashSet::new();
    let mut hidden: HashSet<NodeId> = HashSet::new();
    for s in surfaces.iter().rev() {
        if let Owner::Window(id) = s.owner {
            let area = touched(s);
            // Confined away entirely, or covered: not seen.
            if area.is_empty() || covered.covers(&area) {
                hidden.insert(id);
            } else {
                seen.insert(id);
            }
        }
        // Views and the cursor hide what is below them like any surface.
        for r in cover(s) {
            covered.add_exact(r);
        }
    }
    hidden.retain(|id| !seen.contains(id));
    hidden
}
