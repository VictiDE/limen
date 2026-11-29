//! Where outputs go in the global logical space.
//!
//! An output with a position (from `limen.toml`, the command line or
//! `wlr-output-management`) is put there, unless that overlaps an output
//! placed before it, which is then placed as if it had none (and logged).
//! Outputs without a position go, in order, into the leftmost free spot
//! among x = 0 and the right edges of the outputs placed so far (one that
//! overlaps none of them), top-aligned with the topmost placed output (at
//! y = 0 when none is). So a gap the positioned outputs leave at x = 0 is
//! filled before anything goes after them, and an output placed left of 0
//! gets the next one right beside it.
//! The order is the backend's (connectors in the order the card lists them;
//! headless outputs in the order they were made), so the result is the same
//! every time for the same outputs. Pure; `Limen::relayout` applies it.

use smithay::utils::{Logical, Point, Rectangle, Size};

/// One output to place.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutItem {
    /// For the log.
    pub name: String,
    pub size: Size<i32, Logical>,
    pub position: Option<Point<i32, Logical>>,
}

/// The position of every item, in the same order.
pub fn arrange(items: &[LayoutItem]) -> Vec<Point<i32, Logical>> {
    let mut placed: Vec<Option<Rectangle<i32, Logical>>> = vec![None; items.len()];
    // Positioned ones first, in order.
    for (i, item) in items.iter().enumerate() {
        let Some(position) = item.position else {
            continue;
        };
        let rect = Rectangle::new(position, item.size);
        if let Some(other) = placed
            .iter()
            .enumerate()
            .find_map(|(j, r)| r.filter(|r| r.overlaps(rect)).map(|_| j))
        {
            tracing::warn!(
                output = item.name,
                other = items[other].name,
                "the configured position overlaps another output; placing it after the others"
            );
            continue;
        }
        placed[i] = Some(rect);
    }
    // The others into the leftmost free spot.
    for (i, item) in items.iter().enumerate() {
        if placed[i].is_some() {
            continue;
        }
        let top = placed.iter().flatten().map(|r| r.loc.y).min().unwrap_or(0);
        let mut candidates: Vec<i32> = placed
            .iter()
            .flatten()
            .map(|r| r.loc.x + r.size.w)
            .collect();
        candidates.push(0);
        candidates.sort_unstable();
        // The rightmost edge is always free, so one is found.
        let x = candidates
            .into_iter()
            .find(|&x| {
                let rect = Rectangle::new((x, top).into(), item.size);
                !placed.iter().flatten().any(|r| r.overlaps(rect))
            })
            .unwrap_or(0);
        placed[i] = Some(Rectangle::new((x, top).into(), item.size));
    }
    placed.into_iter().map(|r| r.unwrap().loc).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(w: i32, h: i32, position: Option<(i32, i32)>) -> LayoutItem {
        LayoutItem {
            name: format!("{w}x{h}"),
            size: (w, h).into(),
            position: position.map(Point::from),
        }
    }

    fn points(v: Vec<Point<i32, Logical>>) -> Vec<(i32, i32)> {
        v.into_iter().map(|p| (p.x, p.y)).collect()
    }

    #[test]
    fn outputs_without_positions_go_left_to_right() {
        let items = [
            item(1280, 720, None),
            item(1280, 720, None),
            item(800, 600, None),
        ];
        assert_eq!(points(arrange(&items)), [(0, 0), (1280, 0), (2560, 0)]);
    }

    #[test]
    fn configured_positions_are_kept_and_the_rest_follow() {
        let items = [
            item(1280, 720, None),
            item(1920, 1080, Some((-1920, -200))),
            item(800, 600, None),
        ];
        // The positioned one first; the others after its right edge, at
        // its top.
        assert_eq!(
            points(arrange(&items)),
            [(0, -200), (-1920, -200), (1280, -200)]
        );
    }

    #[test]
    fn a_gap_on_the_left_is_filled_first() {
        // The README's `--outputs "1280x720,1920x1080@1.5+1280+0"`: the
        // second is 1280x720 logical at x = 1280; the first goes to 0.
        let items = [item(1280, 720, None), item(1280, 720, Some((1280, 0)))];
        assert_eq!(points(arrange(&items)), [(0, 0), (1280, 0)]);
        // A gap too narrow: after the positioned one.
        let items = [item(1280, 720, None), item(1920, 1080, Some((1000, 0)))];
        assert_eq!(points(arrange(&items)), [(2920, 0), (1000, 0)]);
        // Two without a position around one in the middle: the first in
        // the gap, the second after it.
        let items = [
            item(800, 600, None),
            item(1280, 720, Some((800, 0))),
            item(800, 600, None),
        ];
        assert_eq!(points(arrange(&items)), [(0, 0), (800, 0), (2080, 0)]);
        // A gap between two positioned ones.
        let items = [
            item(1280, 720, Some((0, 0))),
            item(1280, 720, None),
            item(1280, 720, Some((2560, 0))),
        ];
        assert_eq!(points(arrange(&items)), [(0, 0), (1280, 0), (2560, 0)]);
        // One placed left of 0: the next right beside it, no gap.
        let items = [item(1280, 720, None), item(720, 1280, Some((-1280, 100)))];
        assert_eq!(points(arrange(&items)), [(-560, 100), (-1280, 100)]);
    }

    #[test]
    fn an_overlapping_position_is_ignored() {
        let items = [
            item(1280, 720, Some((0, 0))),
            item(1280, 720, Some((640, 0))),
        ];
        assert_eq!(points(arrange(&items)), [(0, 0), (1280, 0)]);
        // Touching is not overlapping.
        let items = [
            item(1280, 720, Some((0, 0))),
            item(1280, 720, Some((0, 720))),
        ];
        assert_eq!(points(arrange(&items)), [(0, 0), (0, 720)]);
    }

    #[test]
    fn nothing_to_place() {
        assert!(arrange(&[]).is_empty());
    }
}
