//! What changed since the last frame, as a region of pixels.
//!
//! A frame is described by what it would show ([`FrameDescription`]):
//! the working image's size, the transform, the background, and for every
//! surface (back to front) its identity, its buffer contents, where it
//! lands, which part of the buffer it shows, its opacity, clip and glass.
//! [`diff`] compares two descriptions surface by surface:
//!
//! - a surface that appeared or went away damages where it was drawn;
//! - one that moved, was resized, faded, was clipped differently, changed
//!   its glass or changed its place in the stacking order (it is not in the
//!   longest run of surfaces that kept their order) damages where it was
//!   and where it is;
//! - one with new contents damages what its client damaged
//!   (`wl_surface.damage`/`damage_buffer`, accumulated since the commit
//!   this output last drew), mapped through its viewport, buffer transform
//!   and scale onto the output ([`buffer_damage_to_frame`]);
//! - anything else (a new size, transform or background) repaints in full.
//!
//! The cursor is a surface like the others. Glass spreads damage further
//! (what is behind a region changed, so the region changes); that is the
//! frame plan's business, see `passes::material`.

use std::collections::HashMap;

use smithay::{
    reexports::wayland_server::backend::ObjectId,
    utils::{Logical, Rectangle},
};

use super::{
    import::ImportedFrom,
    passes::{
        compose::{QuadClip, UvMap},
        material::GlassRegion,
    },
};

/// A rectangle of whole pixels: `x0, y0` inclusive, `x1, y1` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Rect {
    pub const fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    /// The rectangle of `size` at the origin.
    pub fn of_size(size: (u32, u32)) -> Self {
        Self::new(0, 0, size.0 as i32, size.1 as i32)
    }

    /// The smallest whole-pixel rectangle containing x, y, width, height.
    pub fn around(r: [f32; 4]) -> Self {
        Self::around_bounds([r[0], r[1], r[0] + r[2], r[1] + r[3]])
    }

    /// The smallest whole-pixel rectangle containing x0, y0, x1, y1.
    pub fn around_bounds(b: [f32; 4]) -> Self {
        let clamp = |v: f32| v.clamp(-(1 << 24) as f32, (1 << 24) as f32);
        Self::new(
            clamp(b[0].floor()) as i32,
            clamp(b[1].floor()) as i32,
            clamp(b[2].ceil()) as i32,
            clamp(b[3].ceil()) as i32,
        )
    }

    /// The largest whole-pixel rectangle inside x0, y0, x1, y1.
    pub fn inside_bounds(b: [f32; 4]) -> Self {
        let clamp = |v: f32| v.clamp(-(1 << 24) as f32, (1 << 24) as f32);
        Self::new(
            clamp(b[0].ceil()) as i32,
            clamp(b[1].ceil()) as i32,
            clamp(b[2].floor()) as i32,
            clamp(b[3].floor()) as i32,
        )
    }

    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    pub fn width(&self) -> u32 {
        (self.x1 - self.x0).max(0) as u32
    }

    pub fn height(&self) -> u32 {
        (self.y1 - self.y0).max(0) as u32
    }

    pub fn area(&self) -> u64 {
        u64::from(self.width()) * u64::from(self.height())
    }

    pub fn intersect(&self, o: &Rect) -> Option<Rect> {
        let r = Rect::new(
            self.x0.max(o.x0),
            self.y0.max(o.y0),
            self.x1.min(o.x1),
            self.y1.min(o.y1),
        );
        (!r.is_empty()).then_some(r)
    }

    pub fn overlaps(&self, o: &Rect) -> bool {
        self.x0 < o.x1 && o.x0 < self.x1 && self.y0 < o.y1 && o.y0 < self.y1
    }

    pub fn contains(&self, o: &Rect) -> bool {
        o.is_empty() || (self.x0 <= o.x0 && self.y0 <= o.y0 && self.x1 >= o.x1 && self.y1 >= o.y1)
    }

    /// The bounding box of both.
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        Rect::new(
            self.x0.min(o.x0),
            self.y0.min(o.y0),
            self.x1.max(o.x1),
            self.y1.max(o.y1),
        )
    }

    pub fn grow(&self, by: i32) -> Rect {
        Rect::new(self.x0 - by, self.y0 - by, self.x1 + by, self.y1 + by)
    }

    /// x0, y0, x1, y1 as floats.
    pub fn bounds(&self) -> [f32; 4] {
        [
            self.x0 as f32,
            self.y0 as f32,
            self.x1 as f32,
            self.y1 as f32,
        ]
    }

    /// `self` minus `o`: at most four disjoint pieces, pushed onto `out`.
    pub fn subtract_into(&self, o: &Rect, out: &mut Vec<Rect>) {
        let Some(i) = self.intersect(o) else {
            if !self.is_empty() {
                out.push(*self);
            }
            return;
        };
        // Above and below the intersection, full width; left and right of
        // it, its height.
        let pieces = [
            Rect::new(self.x0, self.y0, self.x1, i.y0),
            Rect::new(self.x0, i.y1, self.x1, self.y1),
            Rect::new(self.x0, i.y0, i.x0, i.y1),
            Rect::new(i.x1, i.y0, self.x1, i.y1),
        ];
        out.extend(pieces.into_iter().filter(|p| !p.is_empty()));
    }
}

/// The most rectangles a damage region keeps; beyond that, neighbours are
/// merged into their bounding boxes.
pub const MAX_RECTS: usize = 16;

/// A set of pixels as disjoint rectangles (a pixel is never in two, so a
/// draw scissored to each of them in turn touches every pixel at most
/// once).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Region {
    rects: Vec<Rect>,
}

impl Region {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_rect(r: Rect) -> Self {
        let mut region = Self::new();
        region.add(r);
        region
    }

    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    pub fn clear(&mut self) {
        self.rects.clear();
    }

    pub fn area(&self) -> u64 {
        self.rects.iter().map(Rect::area).sum()
    }

    pub fn bbox(&self) -> Rect {
        self.rects.iter().fold(Rect::default(), |b, r| b.union(r))
    }

    /// Adds `r` (only the part not in the region yet, so the rectangles
    /// stay disjoint). Past [`MAX_RECTS`] rectangles, neighbours are merged
    /// into their bounding boxes: the region may grow beyond what was
    /// added (right for damage, which may be repainted generously).
    pub fn add(&mut self, r: Rect) {
        self.add_exact(r);
        if self.rects.len() > MAX_RECTS {
            self.simplify(MAX_RECTS);
        }
    }

    /// Adds `r` as one rectangle that may overlap others (unless one holds
    /// it already; ones it holds go), so that a region built of many
    /// overlapping rectangles does not split into ever more pieces. For
    /// regions that are only subtracted from and subtracted
    /// ([`Self::subtract_from`], [`Self::subtract`], [`Self::covers`]),
    /// which overlapping rectangles do not change; [`Self::area`] counts
    /// overlaps twice.
    pub fn add_overlapping(&mut self, r: Rect) {
        if r.is_empty() || self.rects.iter().any(|e| e.contains(&r)) {
            return;
        }
        self.rects.retain(|e| !r.contains(e));
        self.rects.push(r);
    }

    /// Adds `r` and nothing more, however many rectangles that takes (for
    /// what must not grow: where opaque surfaces hide what is below).
    pub fn add_exact(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        if self.rects.iter().any(|e| e.contains(&r)) {
            return;
        }
        // Rectangles `r` covers go; the rest cut `r` into pieces.
        self.rects.retain(|e| !r.contains(e));
        let mut pieces = vec![r];
        for e in &self.rects {
            if !pieces.iter().any(|p| p.overlaps(e)) {
                continue;
            }
            let mut next = Vec::with_capacity(pieces.len() + 3);
            for p in &pieces {
                p.subtract_into(e, &mut next);
            }
            pieces = next;
        }
        self.rects.extend(pieces);
    }

    pub fn add_region(&mut self, other: &Region) {
        for r in &other.rects {
            self.add(*r);
        }
    }

    /// Merges rectangles into bounding boxes until at most `max` are left:
    /// each time the pair whose bounding box adds the fewest pixels.
    pub fn simplify(&mut self, max: usize) {
        let mut rounds = 0;
        while self.rects.len() > max.max(1) {
            rounds += 1;
            if rounds > 4 * MAX_RECTS {
                let b = self.bbox();
                self.rects.clear();
                self.rects.push(b);
                return;
            }
            let mut best = (u64::MAX, 0, 1);
            for i in 0..self.rects.len() {
                for j in i + 1..self.rects.len() {
                    let (a, b) = (self.rects[i], self.rects[j]);
                    let cost = a.union(&b).area() - a.area() - b.area();
                    if cost < best.0 {
                        best = (cost, i, j);
                    }
                }
            }
            let (_, i, j) = best;
            let merged = self.rects[i].union(&self.rects[j]);
            self.rects.swap_remove(j);
            self.rects.swap_remove(i);
            // The box may cover others, or parts of them.
            let mut rest = Vec::with_capacity(self.rects.len() + 4);
            for e in &self.rects {
                e.subtract_into(&merged, &mut rest);
            }
            rest.push(merged);
            self.rects = rest;
        }
    }

    pub fn intersects(&self, r: &Rect) -> bool {
        self.rects.iter().any(|e| e.overlaps(r))
    }

    pub fn intersects_region(&self, o: &Region) -> bool {
        o.rects.iter().any(|r| self.intersects(r))
    }

    /// The part of the region inside `r`.
    pub fn clipped(&self, r: &Rect) -> Region {
        Region {
            rects: self.rects.iter().filter_map(|e| e.intersect(r)).collect(),
        }
    }

    /// Whether every pixel of `r` is in the region.
    pub fn covers(&self, r: &Rect) -> bool {
        let mut left = Vec::new();
        self.subtract_from(r, &mut left);
        left.is_empty()
    }

    /// `r` minus the region, pushed onto `out` as disjoint pieces.
    pub fn subtract_from(&self, r: &Rect, out: &mut Vec<Rect>) {
        if r.is_empty() {
            return;
        }
        let mut left = Vec::with_capacity(8);
        left.push(*r);
        let mut next = Vec::with_capacity(8);
        for e in &self.rects {
            // Every piece lies inside `r`.
            if !e.overlaps(r) || !left.iter().any(|p| p.overlaps(e)) {
                continue;
            }
            next.clear();
            for p in &left {
                p.subtract_into(e, &mut next);
            }
            std::mem::swap(&mut left, &mut next);
            if left.is_empty() {
                return;
            }
        }
        out.extend(left);
    }

    /// The region minus `r`.
    pub fn subtract(&mut self, r: &Rect) {
        if !self.intersects(r) {
            return;
        }
        let mut rest = Vec::with_capacity(self.rects.len() + 4);
        for e in &self.rects {
            e.subtract_into(r, &mut rest);
        }
        self.rects = rest;
    }
}

/// Which surface a drawn quad is, from one frame to the next: the
/// `wl_surface` and how many times it was drawn before in the same frame
/// (a window and its views draw the same surface), or the cursor.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SurfaceKey {
    Surface(ObjectId, u32),
    Cursor(u32),
    /// The shadow of a window (`scene::fx`), drawn before this surface.
    Shadow(ObjectId, u32),
    /// A solid rectangle limen draws over everything (`Renderer::signs`).
    Sign(u32),
}

/// One drawn surface, as far as damage is concerned.
#[derive(Debug, Clone, PartialEq)]
pub struct DrawnSurface {
    pub key: SurfaceKey,
    pub contents: ImportedFrom,
    /// x, y, width, height in output pixels.
    pub dst: [f32; 4],
    pub src: Rectangle<f64, Logical>,
    /// The texture coordinates across the quad.
    pub uv: UvMap,
    /// The texture's alpha is ignored.
    pub opaque: bool,
    pub opacity: f32,
    pub clip: Option<QuadClip>,
    /// A window's effects on the quad (colour, or the quad is a shadow).
    pub fx: crate::render::passes::compose::QuadFx,
    /// The glass drawn under the surface, if any, with the surface's
    /// opacity and clip applied. Glass reads what is behind it, so a change
    /// anywhere in a region's dependency area must dirty the region (see
    /// `passes::material`).
    pub glass: Vec<GlassRegion>,
}

impl DrawnSurface {
    /// Every pixel the surface and its glass may touch.
    pub fn bounds(&self) -> Rect {
        let mut r = Rect::around(self.dst);
        for g in &self.glass {
            r = r.union(&Rect::around_bounds(g.bounds));
        }
        r
    }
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

/// What changed about one surface.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceChange {
    /// Its index in the last frame, if it was there.
    pub old: Option<usize>,
    /// Its index in this frame, if it is there.
    pub new: Option<usize>,
    /// The pixels it changed.
    pub region: Region,
}

/// What changed between two frames.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Changes {
    /// Every pixel that changed (before glass spreads it).
    pub region: Region,
    /// Per surface that changed.
    pub surfaces: Vec<SurfaceChange>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Damage {
    /// The frame would look exactly like the last one.
    None,
    /// Repaint everything.
    Full,
    /// Repaint what changed.
    Partial(Changes),
}

/// The indices (into `seq`) of a longest strictly increasing subsequence.
fn longest_increasing(seq: &[usize]) -> Vec<usize> {
    // tails[k]: index into seq of the smallest tail of a run of length k+1.
    let mut tails: Vec<usize> = Vec::new();
    let mut prev: Vec<Option<usize>> = vec![None; seq.len()];
    for (i, &v) in seq.iter().enumerate() {
        let k = tails.partition_point(|&t| seq[t] < v);
        if k > 0 {
            prev[i] = Some(tails[k - 1]);
        }
        if k == tails.len() {
            tails.push(i);
        } else {
            tails[k] = i;
        }
    }
    let mut out = Vec::with_capacity(tails.len());
    let mut at = tails.last().copied();
    while let Some(i) = at {
        out.push(i);
        at = prev[i];
    }
    out.reverse();
    out
}

/// Compares two frames. `contents[i]` is the damage of surface `i` of
/// `new` when only its contents changed (`None`: all of it).
pub fn diff(old: &FrameDescription, new: &FrameDescription, contents: &[Option<Region>]) -> Damage {
    if old.size != new.size || old.transform != new.transform || old.background != new.background {
        return Damage::Full;
    }
    let old_index: HashMap<&SurfaceKey, usize> = old
        .surfaces
        .iter()
        .enumerate()
        .map(|(i, s)| (&s.key, i))
        .collect();
    // Surfaces in both, in this frame's order, with their old index.
    let matched: Vec<(usize, usize)> = new
        .surfaces
        .iter()
        .enumerate()
        .filter_map(|(i, s)| old_index.get(&s.key).map(|&o| (i, o)))
        .collect();
    let olds: Vec<usize> = matched.iter().map(|&(_, o)| o).collect();
    let mut kept_order = vec![false; new.surfaces.len()];
    for k in longest_increasing(&olds) {
        kept_order[matched[k].0] = true;
    }
    let mut seen_old = vec![false; old.surfaces.len()];
    let mut changes = Changes::default();
    let push = |changes: &mut Changes, old: Option<usize>, new: Option<usize>, region: Region| {
        if region.is_empty() {
            return;
        }
        changes.region.add_region(&region);
        changes.surfaces.push(SurfaceChange { old, new, region });
    };
    for (i, s) in new.surfaces.iter().enumerate() {
        let Some(&o) = old_index.get(&s.key) else {
            push(&mut changes, None, Some(i), Region::from_rect(s.bounds()));
            continue;
        };
        seen_old[o] = true;
        let was = &old.surfaces[o];
        let moved = !kept_order[i]
            || was.dst != s.dst
            || was.src != s.src
            || was.uv != s.uv
            || was.opaque != s.opaque
            || was.opacity != s.opacity
            || was.clip != s.clip
            || was.fx != s.fx
            || was.glass != s.glass;
        if moved {
            let mut region = Region::from_rect(was.bounds());
            region.add(s.bounds());
            push(&mut changes, Some(o), Some(i), region);
        } else if was.contents != s.contents {
            let region = match contents.get(i) {
                Some(Some(r)) => r.clipped(&s.bounds()),
                _ => Region::from_rect(Rect::around(s.dst)),
            };
            push(&mut changes, Some(o), Some(i), region);
        }
    }
    for (o, was) in old.surfaces.iter().enumerate() {
        if !seen_old[o] {
            push(&mut changes, Some(o), None, Region::from_rect(was.bounds()));
        }
    }
    if changes.region.is_empty() {
        Damage::None
    } else {
        Damage::Partial(changes)
    }
}

/// Maps a surface's buffer damage (rectangles in buffer pixels) onto the
/// output: through the inverse of `uv` (the quad's texture coordinates in
/// buffer space, before any `Y_INVERT` flip), onto `dst`, grown by the
/// footprint of a texel there (bilinear filtering reads neighbours) and
/// one pixel, and clipped to `dst`.
pub fn buffer_damage_to_frame(
    rects: impl IntoIterator<Item = [i32; 4]>,
    texture: (u32, u32),
    uv: &UvMap,
    dst: [f32; 4],
) -> Option<Region> {
    let (tw, th) = (f64::from(texture.0), f64::from(texture.1));
    let (ox, oy) = (f64::from(uv.origin[0]), f64::from(uv.origin[1]));
    let (xu, xv) = (f64::from(uv.x[0]), f64::from(uv.x[1]));
    let (yu, yv) = (f64::from(uv.y[0]), f64::from(uv.y[1]));
    let det = xu * yv - yu * xv;
    if det.abs() < 1e-12 || tw <= 0.0 || th <= 0.0 {
        return None;
    }
    let (dx, dy, dw, dh) = (
        f64::from(dst[0]),
        f64::from(dst[1]),
        f64::from(dst[2]),
        f64::from(dst[3]),
    );
    // Output pixels per texel, along the quad's axes.
    let texel_u = (xu * tw).abs().max((xv * th).abs());
    let texel_v = (yu * tw).abs().max((yv * th).abs());
    let per_texel_x = if texel_u > 0.0 { dw / texel_u } else { dw };
    let per_texel_y = if texel_v > 0.0 { dh / texel_v } else { dh };
    let grow_x = per_texel_x.max(1.0).ceil() + 1.0;
    let grow_y = per_texel_y.max(1.0).ceil() + 1.0;
    let whole = Rect::around(dst);
    let mut region = Region::new();
    for [x, y, w, h] in rects {
        if w <= 0 || h <= 0 {
            continue;
        }
        let corners = [
            (f64::from(x), f64::from(y)),
            (f64::from(x + w), f64::from(y)),
            (f64::from(x), f64::from(y + h)),
            (f64::from(x + w), f64::from(y + h)),
        ];
        let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        for (px, py) in corners {
            // uv = origin + a * x + b * y; solve for (a, b).
            let (u, v) = (px / tw - ox, py / th - oy);
            let a = (u * yv - yu * v) / det;
            let c = (xu * v - u * xv) / det;
            let (sx, sy) = (dx + a * dw, dy + c * dh);
            b = [b[0].min(sx), b[1].min(sy), b[2].max(sx), b[3].max(sy)];
        }
        let r = Rect::around_bounds([
            (b[0] - grow_x) as f32,
            (b[1] - grow_y) as f32,
            (b[2] + grow_x) as f32,
            (b[3] + grow_y) as f32,
        ]);
        if let Some(r) = r.intersect(&whole) {
            region.add(r);
        }
    }
    Some(region)
}

#[derive(Debug, Default)]
pub struct DamageTracker {
    last: Option<FrameDescription>,
    /// The description `last` replaced: the last frame that was drawn,
    /// when the newest one turns out to have failed (`render::errors`).
    previous: Option<FrameDescription>,
}

impl DamageTracker {
    /// The last frame's description, if it is known.
    pub fn last(&self) -> Option<&FrameDescription> {
        self.last.as_ref()
    }

    /// Compares `frame` with the last frame and remembers it.
    pub fn damage(&mut self, frame: FrameDescription, contents: &[Option<Region>]) -> Damage {
        let damage = match &self.last {
            None => Damage::Full,
            Some(last) if *last == frame => Damage::None,
            Some(last) => diff(last, &frame, contents),
        };
        if damage != Damage::None {
            self.previous = self.last.replace(frame);
        }
        damage
    }

    /// The frame before the last one (see [`Self::previous`] field).
    pub fn previous(&self) -> Option<&FrameDescription> {
        self.previous.as_ref()
    }

    /// Forgets the last frame, so the next one is painted in full (for
    /// example after a failed submission or a lost device).
    pub fn reset(&mut self) {
        self.last = None;
        self.previous = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::passes::compose::UvMap;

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
        assert_eq!(tracker.damage(frame(0.1), &[]), Damage::Full);
        assert_eq!(tracker.damage(frame(0.1), &[]), Damage::None);
        assert_eq!(tracker.damage(frame(0.2), &[]), Damage::Full);
        tracker.reset();
        assert_eq!(tracker.damage(frame(0.2), &[]), Damage::Full);
    }

    #[test]
    fn regions_stay_disjoint() {
        let mut r = Region::new();
        r.add(Rect::new(0, 0, 10, 10));
        r.add(Rect::new(5, 5, 15, 15));
        r.add(Rect::new(2, 2, 4, 4));
        assert_eq!(r.area(), 100 + 100 - 25);
        for (i, a) in r.rects().iter().enumerate() {
            for b in &r.rects()[i + 1..] {
                assert!(!a.overlaps(b), "{a:?} {b:?}");
            }
        }
        assert!(r.covers(&Rect::new(0, 0, 10, 10)));
        assert!(!r.covers(&Rect::new(0, 0, 16, 10)));
        let mut out = Vec::new();
        r.subtract_from(&Rect::new(0, 0, 20, 20), &mut out);
        let left: u64 = out.iter().map(Rect::area).sum();
        assert_eq!(left, 400 - r.area());
        r.subtract(&Rect::new(0, 0, 10, 10));
        assert_eq!(r.area(), 175 - 100);
    }

    #[test]
    fn many_rectangles_are_merged_and_stay_disjoint() {
        let mut r = Region::new();
        for i in 0..40 {
            r.add(Rect::new(
                i * 30,
                (i % 7) * 25,
                i * 30 + 10,
                (i % 7) * 25 + 10,
            ));
        }
        assert!(r.rects().len() <= MAX_RECTS);
        for i in 0..40 {
            assert!(r.covers(&Rect::new(
                i * 30,
                (i % 7) * 25,
                i * 30 + 10,
                (i % 7) * 25 + 10
            )));
        }
        for (i, a) in r.rects().iter().enumerate() {
            for b in &r.rects()[i + 1..] {
                assert!(!a.overlaps(b), "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn longest_run_in_order() {
        assert_eq!(longest_increasing(&[0, 1, 2]), vec![0, 1, 2]);
        // A raised to the top: B and C kept their order.
        assert_eq!(longest_increasing(&[1, 2, 0]), vec![0, 1]);
        assert_eq!(longest_increasing(&[]), Vec::<usize>::new());
        assert_eq!(longest_increasing(&[3, 0, 1, 4, 2]).len(), 3);
    }

    #[test]
    fn buffer_damage_lands_where_the_buffer_is_drawn() {
        // A 100x50 buffer drawn 1:1 at (10, 20).
        let uv = UvMap::rect([0.0, 0.0, 1.0, 1.0]);
        let r = buffer_damage_to_frame([[5, 5, 2, 3]], (100, 50), &uv, [10.0, 20.0, 100.0, 50.0])
            .unwrap();
        // Grown by 2 (a texel is a pixel, plus one).
        assert_eq!(r.rects(), &[Rect::new(13, 23, 19, 30)]);
        // Scaled up twice: a texel is two pixels.
        let r = buffer_damage_to_frame([[5, 5, 2, 3]], (100, 50), &uv, [0.0, 0.0, 200.0, 100.0])
            .unwrap();
        assert_eq!(r.rects(), &[Rect::new(7, 7, 17, 19)]);
        // Rotated by 90 (the uv map of `surface_uv` for Transform::_90):
        // buffer x runs down the quad, buffer y from right to left.
        let uv = UvMap {
            origin: [1.0, 0.0],
            x: [0.0, 1.0],
            y: [-1.0, 0.0],
        };
        let r = buffer_damage_to_frame([[0, 0, 10, 5]], (100, 50), &uv, [0.0, 0.0, 50.0, 100.0])
            .unwrap();
        // Buffer rows 0..5 are the quad's left 5 columns, buffer columns
        // 0..10 its bottom 10 rows; grown by 2 and clipped to the quad.
        assert_eq!(r.rects(), &[Rect::new(0, 88, 7, 100)]);
    }
}
