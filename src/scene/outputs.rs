//! The outputs of the layout, as the scene sees them.
//!
//! The scene keeps the outputs that are part of the layout (enabled and
//! driven by the backend), in the backend's order. One is the *primary*
//! output: where things go that belong to no output yet (a window before
//! the window manager places it, the fallback placement, layer surfaces
//! that name no output), and what the window manager hears is primary
//! (`limen_output_v1.primary`). It is the output `limen.toml` marks with
//! `[[output]] primary = true`, else the one at the layout's origin (so
//! that swapping two outputs' positions swaps the default primary too),
//! else the first in the backend's order ([`choose_primary`]). A new
//! primary moves nothing that is already somewhere. Each output's area is computed
//! from its smithay `Output` (`crate::output::logical_area`), so a new
//! mode, scale, transform or position is seen at once.

use smithay::{
    output::Output,
    utils::{Logical, Point, Rectangle},
};

use super::Scene;

/// What decides whether an output is the primary one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrimaryCandidate {
    /// `limen.toml` marks its entry `primary = true`.
    pub marked: bool,
    /// Its area starts at the layout's origin, 0, 0.
    pub at_origin: bool,
}

/// The primary output among `outputs` (in the backend's order): the marked
/// one, else the one at the origin, else the first.
pub fn choose_primary(outputs: &[PrimaryCandidate]) -> Option<usize> {
    outputs
        .iter()
        .position(|o| o.marked)
        .or_else(|| outputs.iter().position(|o| o.at_origin))
        .or_else(|| (!outputs.is_empty()).then_some(0))
}
use crate::output::{contains, logical_area, nearest_in, overlap};

impl Scene {
    /// The outputs of the layout, in the backend's order.
    pub fn outputs(&self) -> &[Output] {
        &self.outputs
    }

    /// The primary output (see the module documentation); the first of
    /// the layout until one is chosen.
    pub fn primary_output(&self) -> Option<&Output> {
        self.primary
            .as_ref()
            .filter(|p| self.outputs.contains(p))
            .or_else(|| self.outputs.first())
    }

    /// Whether a primary output was chosen (and is still in the layout).
    pub fn primary_is_set(&self) -> bool {
        self.primary
            .as_ref()
            .is_some_and(|p| self.outputs.contains(p))
    }

    pub(crate) fn set_primary(&mut self, output: Option<Output>) {
        self.primary = output;
    }

    /// The primary output's area (empty without outputs).
    pub fn output_area(&self) -> Rectangle<i32, Logical> {
        self.primary_output().map(logical_area).unwrap_or_default()
    }

    /// Whether `output` is part of the layout.
    pub fn has_output(&self, output: &Output) -> bool {
        self.outputs.contains(output)
    }

    /// The output with this connector name.
    pub fn output_named(&self, name: &str) -> Option<&Output> {
        self.outputs.iter().find(|o| o.name() == name)
    }

    pub(crate) fn add_output(&mut self, output: Output, index: usize) {
        if !self.outputs.contains(&output) {
            let index = index.min(self.outputs.len());
            self.outputs.insert(index, output);
        }
    }

    pub(crate) fn remove_output(&mut self, output: &Output) -> bool {
        let before = self.outputs.len();
        self.outputs.retain(|o| o != output);
        self.outputs.len() != before
    }

    /// The output under `point` (global logical coordinates).
    pub fn output_at(&self, point: Point<f64, Logical>) -> Option<&Output> {
        self.outputs
            .iter()
            .find(|o| contains(logical_area(o), point))
    }

    /// The output that shows most of `rect` (x, y, width, height); `None`
    /// when no output shows any of it.
    pub fn output_for_rect(&self, rect: [f64; 4]) -> Option<&Output> {
        self.outputs
            .iter()
            .map(|o| (o, overlap(rect, logical_area(o))))
            .filter(|(_, a)| *a > 0.0)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(o, _)| o)
    }

    /// Every output that shows part of `rect`.
    pub fn outputs_for_rect(&self, rect: [f64; 4]) -> Vec<&Output> {
        self.outputs
            .iter()
            .filter(|o| overlap(rect, logical_area(o)) > 0.0)
            .collect()
    }

    /// The point of the layout nearest to `point`: `point` itself if an
    /// output shows it, else the nearest point of the nearest output. The
    /// pointer moves only within the layout this way, and slides along an
    /// edge between outputs of different sizes instead of sticking at a
    /// corner no output covers.
    pub fn nearest_in_layout(&self, point: Point<f64, Logical>) -> Point<f64, Logical> {
        if self.output_at(point).is_some() || self.outputs.is_empty() {
            return point;
        }
        self.outputs
            .iter()
            .map(|o| nearest_in(logical_area(o), point))
            .min_by(|a, b| {
                let d = |p: &Point<f64, Logical>| (p.x - point.x).powi(2) + (p.y - point.y).powi(2);
                d(a).total_cmp(&d(b))
            })
            .unwrap_or(point)
    }

    /// The smallest rectangle around every output.
    pub fn layout_bounds(&self) -> Rectangle<i32, Logical> {
        let mut rects = self.outputs.iter().map(logical_area);
        let Some(first) = rects.next() else {
            return Rectangle::default();
        };
        rects.fold(first, |a, b| a.merge(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(marked: bool, at_origin: bool) -> PrimaryCandidate {
        PrimaryCandidate { marked, at_origin }
    }

    #[test]
    fn the_marked_output_then_the_origin_then_the_first() {
        assert_eq!(choose_primary(&[]), None);
        assert_eq!(choose_primary(&[c(false, false), c(false, false)]), Some(0));
        assert_eq!(choose_primary(&[c(false, false), c(false, true)]), Some(1));
        assert_eq!(choose_primary(&[c(false, true), c(true, false)]), Some(1));
    }
}
