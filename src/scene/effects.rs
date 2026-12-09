//! Window animations drawn through the user's shaders: when each runs and
//! what one frame draws of it (`docs/animation-shaders.md`).
//!
//! - **open**: from the first frame a window is drawn in, for a duration
//!   along a curve;
//! - **close**: from a [`Snapshot`] taken as the window went, drawn where
//!   it was, below the node that was above it, for a duration;
//! - **resize**: the old picture ([`Snapshot`] taken before the commit with
//!   the new size applied) and the live window, while the node's box moves
//!   from the old size to the new one.
//!
//! The scene only keeps them; `Limen` decides whether one starts (a shader
//! for that kind, motion on), and the renderer draws them.

use std::time::Duration;

use smithay::utils::Size;

use super::{NodeId, Owner, Scene, SceneClip, SceneSurface};
use crate::{
    motion::{CubicBezier, Spring, target::MAX_MOTION},
    render::effects::{EffectKind, EffectValues, FrameEffect, FrozenDraw, Snapshot},
};

/// The most closing windows kept at a time; a newer one drops the oldest.
pub const MAX_CLOSING: usize = 4;

/// How a timed animation's progress runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Curve {
    Bezier(CubicBezier),
    /// From 0 to 1 like a node's spring; the duration is the spring's.
    Spring(Spring),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timing {
    pub duration: Duration,
    pub curve: Curve,
}

impl Timing {
    /// The progress `elapsed` after the start: clamped to 0..1, before
    /// clamping, and whether the animation is over.
    pub fn at(&self, elapsed: Duration) -> (f64, f64, bool) {
        match self.curve {
            Curve::Bezier(curve) => {
                let duration = self.duration.as_secs_f64().max(1e-3);
                let x = (elapsed.as_secs_f64() / duration).clamp(0.0, 1.0);
                let raw = curve.ease(x);
                (raw.clamp(0.0, 1.0), raw, x >= 1.0)
            }
            Curve::Spring(spring) => {
                let (x, v) = spring.step(-1.0, 0.0, elapsed.as_secs_f64());
                if (x.abs() < 1e-3 && v.abs() < 1e-2) || elapsed >= MAX_MOTION {
                    return (1.0, 1.0, true);
                }
                let raw = 1.0 + x;
                (raw.clamp(0.0, 1.0), raw, false)
            }
        }
    }
}

/// An open or close under way.
#[derive(Debug, Clone)]
pub struct Timed {
    pub start: Duration,
    pub timing: Timing,
    pub seed: f32,
}

/// A resize under way.
#[derive(Debug, Clone)]
pub struct Resize {
    pub start: Duration,
    pub seed: f32,
    /// The old picture.
    pub prev: Snapshot,
    /// The box size before scaling, from and to.
    pub from: [f64; 2],
    pub to: [f64; 2],
}

/// Where a window was drawn when it closed.
#[derive(Debug, Clone, Copy)]
pub struct Placement {
    pub origin: [f64; 2],
    /// Box fitting times scale, per axis.
    pub factor: [f64; 2],
    pub opacity: f32,
    pub clip: Option<SceneClip>,
    pub bounds: Option<[f64; 4]>,
}

/// A window closing: its snapshot and where it was.
#[derive(Debug, Clone)]
pub struct Closing {
    pub timed: Timed,
    pub snapshot: Snapshot,
    pub placement: Placement,
    /// The node it was right below; `None`: above every node.
    pub above: Option<NodeId>,
}

/// The lock's last picture after an unlock (`docs/lock-security.md`):
/// drawn over the session, from opaque to gone, so that the session comes
/// out from under the lock instead of replacing it in one frame. Taken at
/// the unlock, which the lock client sends only once the person is
/// authenticated; nothing of it exists while the session is locked.
#[derive(Debug, Clone)]
pub struct Veil {
    /// Its timing; it starts at the first frame that draws it (a frame the
    /// GPU takes long over still shows the whole lock, then all of the
    /// fade).
    pub timed: Timed,
    /// No frame has drawn it yet.
    pub waiting: bool,
    /// The lock surfaces as they were drawn, global logical coordinates.
    pub surfaces: Vec<FrozenDraw>,
}

/// The animations under way, and the snapshots waiting for a resize.
#[derive(Debug, Default)]
pub struct SceneEffects {
    pub open: Vec<(NodeId, Timed)>,
    pub resize: Vec<(NodeId, Resize)>,
    pub closing: Vec<Closing>,
    /// Taken before a commit with a new size applies, until it does.
    pub pending_resize: Vec<(NodeId, Snapshot)>,
    /// Animations started, per kind (`EffectKind::index`).
    pub started: [u64; 3],
    /// The lock's picture fading out after an unlock.
    pub veil: Option<Veil>,
    /// Unlocks that faded out so (for tests and the debug state).
    pub veils: u64,
}

impl SceneEffects {
    /// Nothing under way (snapshots waiting for a resize do not count: they
    /// draw nothing).
    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
            && self.resize.is_empty()
            && self.closing.is_empty()
            && self.veil.is_none()
    }

    /// Ends every animation, as motion ends on its targets.
    pub fn finish(&mut self) {
        self.open.clear();
        self.resize.clear();
        self.closing.clear();
        self.pending_resize.clear();
        self.veil = None;
    }

    /// A window's animations and snapshots go (it went, or unmapped).
    pub fn forget(&mut self, id: NodeId) {
        self.open.retain(|(n, _)| *n != id);
        self.resize.retain(|(n, _)| *n != id);
        self.pending_resize.retain(|(n, _)| *n != id);
    }

    /// How many snapshots are kept now (closing windows, resizes and their
    /// pending pictures).
    pub fn snapshots(&self) -> usize {
        self.closing.len() + self.resize.len() + self.pending_resize.len()
    }
}

/// A number in [0, 1) that differs between animations.
fn seed(id: NodeId, start: Duration) -> f32 {
    let mut x = id.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (start.as_nanos() as u64);
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 33;
    (x >> 40) as f32 / (1u64 << 24) as f32
}

impl Scene {
    /// Drops the animations that are over; whether any is left.
    pub(super) fn advance_effects(&mut self, now: Duration) -> bool {
        let done = |t: &Timed| t.timing.at(now.saturating_sub(t.start)).2;
        self.effects.open.retain(|(_, t)| !done(t));
        self.effects.closing.retain(|c| !done(&c.timed));
        // (One no frame drew within a second, no monitor being on, goes.)
        let gone = |v: &Veil| {
            if v.waiting {
                now.saturating_sub(v.timed.start) > Duration::from_secs(1)
            } else {
                done(&v.timed)
            }
        };
        if self.effects.veil.as_ref().is_some_and(gone) {
            self.effects.veil = None;
        }
        let windows = &self.windows;
        self.effects.resize.retain(|(id, _)| {
            windows
                .iter()
                .any(|w| w.id == *id && w.is_visible() && w.props.size.is_moving())
        });
        !self.effects.is_empty()
    }

    /// Window `id` opens now.
    pub fn start_open(&mut self, id: NodeId, now: Duration, timing: Timing) {
        self.effects.forget(id);
        self.effects.open.push((
            id,
            Timed {
                start: now,
                timing,
                seed: seed(id, now),
            },
        ));
        self.effects.started[EffectKind::Open.index()] += 1;
    }

    /// Window `id`, shown now, closes: its snapshot is drawn where it is
    /// for `timing`. Returns false (nothing kept) if it was not shown or
    /// nothing of it is on the GPU.
    pub fn start_close(&mut self, id: NodeId, now: Duration, timing: Timing, device: u64) -> bool {
        let Some(node) = self.node(id) else {
            return false;
        };
        if !node.is_visible() || self.lock.is_locked() {
            return false;
        }
        let Some((local, content)) = self.window_local_surfaces(id) else {
            return false;
        };
        let Some(snapshot) = Snapshot::take(&local, content, device) else {
            tracing::debug!(surfaces = local.len(), "no snapshot of a closing window");
            return false;
        };
        let props = self.sampled(&node.props);
        let transform = self.transform(&props, node.committed_size());
        let (origin, factor, opacity) = transform.parts();
        let placement = Placement {
            origin,
            factor,
            opacity,
            clip: Self::clip(&props, &transform),
            bounds: self.confinement(&node.props),
        };
        let above = self
            .stacking
            .iter()
            .position(|s| *s == id)
            .and_then(|i| self.stacking.get(i + 1))
            .copied();
        // Those that were right below it go below what was above it.
        for c in &mut self.effects.closing {
            if c.above == Some(id) {
                c.above = above;
            }
        }
        self.effects.forget(id);
        if self.effects.closing.len() >= MAX_CLOSING {
            self.effects.closing.remove(0);
        }
        self.effects.closing.push(Closing {
            timed: Timed {
                start: now,
                timing,
                seed: seed(id, now),
            },
            snapshot,
            placement,
            above,
        });
        self.effects.started[EffectKind::Close.index()] += 1;
        true
    }

    /// The session is being unlocked: what the lock surfaces show now is
    /// kept, to be drawn over the session for `timing` from opaque to gone
    /// ([`Self::frame_veil`]). Called while still locked, so that
    /// [`Self::visible_surfaces`] lists the lock surfaces only. Returns
    /// whether anything was kept (nothing on the GPU of `device`: the
    /// session shows at once).
    pub fn start_veil(&mut self, now: Duration, timing: Timing, device: u64) -> bool {
        self.effects.veil = None;
        if !self.lock.is_locked() {
            return false;
        }
        let mut surfaces = Vec::new();
        // Only the lock's own surfaces (what else is shown while locked,
        // the cursor, is drawn on its own).
        for s in self
            .visible_surfaces()
            .into_iter()
            .filter(|s| s.owner == Owner::Lock)
        {
            let Some(snapshot) =
                Snapshot::take(std::slice::from_ref(&s), [s.dst[2], s.dst[3]], device)
            else {
                continue;
            };
            surfaces.extend(snapshot.surfaces.into_iter().map(|f| FrozenDraw {
                surface: f,
                dst: s.dst,
                opacity: s.opacity,
                clip: s.clip,
                bounds: s.bounds,
            }));
        }
        if surfaces.is_empty() {
            return false;
        }
        self.effects.veil = Some(Veil {
            timed: Timed {
                start: now,
                timing,
                seed: 0.0,
            },
            waiting: true,
            surfaces,
        });
        self.effects.veils += 1;
        true
    }

    /// What a frame draws of the lock's picture over the session at `now`
    /// (its presentation time): its surfaces, more transparent as the
    /// fade goes on, the first such frame the whole lock. Nothing while
    /// locked.
    pub fn frame_veil(&mut self, now: Duration) -> Vec<FrozenDraw> {
        let locked = self.lock.is_locked();
        let Some(veil) = self.effects.veil.as_mut().filter(|_| !locked) else {
            return Vec::new();
        };
        if veil.waiting {
            veil.waiting = false;
            veil.timed.start = now;
        }
        let (progress, _, done) = veil.timed.timing.at(now.saturating_sub(veil.timed.start));
        if done {
            return Vec::new();
        }
        let left = (1.0 - progress) as f32;
        veil.surfaces
            .iter()
            .map(|d| FrozenDraw {
                opacity: d.opacity * left,
                ..d.clone()
            })
            .collect()
    }

    /// Window `id` is about to take a commit of another size: its picture
    /// now is kept for the resize that follows ([`Self::start_resize`]).
    pub fn take_resize_snapshot(&mut self, id: NodeId, device: u64) {
        self.effects.pending_resize.retain(|(n, _)| *n != id);
        if self.effects.open.iter().any(|(n, _)| *n == id) {
            // Opening: the open goes on.
            return;
        }
        let Some((local, content)) = self.window_local_surfaces(id) else {
            return;
        };
        if let Some(snapshot) = Snapshot::take(&local, content, device) {
            self.effects.pending_resize.push((id, snapshot));
        }
    }

    /// Window `id`'s commit of another size applied: if a picture was kept
    /// for it and its box now moves to the new size, the resize starts.
    pub fn start_resize(&mut self, id: NodeId, now: Duration) {
        let Some(i) = self
            .effects
            .pending_resize
            .iter()
            .position(|(n, _)| *n == id)
        else {
            return;
        };
        let (_, prev) = self.effects.pending_resize.swap_remove(i);
        let Some(node) = self.node(id) else {
            return;
        };
        let size = &node.props.size;
        if !size.is_moving() || !node.is_visible() {
            return;
        }
        let (from, to) = (size.value(), size.target());
        if from == to {
            return;
        }
        self.effects.resize.retain(|(n, _)| *n != id);
        self.effects.resize.push((
            id,
            Resize {
                start: now,
                seed: seed(id, now),
                prev,
                from,
                to,
            },
        ));
        self.effects.started[EffectKind::Resize.index()] += 1;
    }

    /// What a frame draws of the animations, at `now` (its presentation
    /// time), given the frame's surfaces: closing windows first, so that
    /// each animation's quads stay together where two go in at one place.
    pub fn frame_effects(&self, surfaces: &[SceneSurface], now: Duration) -> Vec<FrameEffect> {
        let mut out = Vec::new();
        if self.lock.is_locked() {
            return out;
        }
        self.window_shader_effects(surfaces, now, &mut out);
        if self.effects.is_empty() {
            return out;
        }
        let of_node = |owner: Owner, id: NodeId| match owner {
            Owner::Window(n) | Owner::Decoration(n) | Owner::Shell(n) | Owner::View(n) => n == id,
            _ => false,
        };
        // Above every node: before the first top or overlay layer surface.
        let top = surfaces
            .iter()
            .position(|s| match s.owner {
                Owner::Layer(l) => self.layer(l).is_some_and(|l| {
                    matches!(
                        l.surface.layer(),
                        smithay::wayland::shell::wlr_layer::Layer::Top
                            | smithay::wayland::shell::wlr_layer::Layer::Overlay
                    )
                }),
                _ => false,
            })
            .unwrap_or(surfaces.len());
        for c in &self.effects.closing {
            let at = c
                .above
                .and_then(|a| surfaces.iter().position(|s| of_node(s.owner, a)))
                .unwrap_or(top);
            let p = &c.placement;
            let frozen = c
                .snapshot
                .surfaces
                .iter()
                .map(|f| FrozenDraw {
                    surface: f.clone(),
                    dst: [
                        p.origin[0] + f.local[0] * p.factor[0],
                        p.origin[1] + f.local[1] * p.factor[1],
                        f.local[2] * p.factor[0],
                        f.local[3] * p.factor[1],
                    ],
                    opacity: p.opacity,
                    clip: p.clip.filter(|_| f.clipped),
                    bounds: p.bounds.filter(|_| f.confined),
                })
                .collect();
            let size = [
                c.snapshot.content[0] * p.factor[0],
                c.snapshot.content[1] * p.factor[1],
            ];
            let elapsed = now.saturating_sub(c.timed.start);
            let (progress, raw, _) = c.timed.timing.at(elapsed);
            out.push(FrameEffect {
                kind: EffectKind::Close,
                live: 0..0,
                at,
                frozen,
                prev: Vec::new(),
                geometry: [p.origin[0], p.origin[1], size[0], size[1]],
                values: values(progress, raw, elapsed, c.timed.seed, size, size, size),
                program: None,
            });
        }
        let live = |id: NodeId| {
            let first = surfaces.iter().position(
                |s| matches!(s.owner, Owner::Window(n) | Owner::Decoration(n) if n == id),
            )?;
            let count = surfaces[first..]
                .iter()
                .take_while(
                    |s| matches!(s.owner, Owner::Window(n) | Owner::Decoration(n) if n == id),
                )
                .count();
            Some(first..first + count)
        };
        for (id, t) in &self.effects.open {
            let (Some(node), Some(range)) = (self.node(*id), live(*id)) else {
                continue;
            };
            let props = self.sampled(&node.props);
            let transform = self.transform(&props, node.committed_size());
            let (origin, factor, _) = transform.parts();
            let content = node.committed_size();
            let size = [
                f64::from(content.w) * factor[0],
                f64::from(content.h) * factor[1],
            ];
            let elapsed = now.saturating_sub(t.start);
            let (progress, raw, _) = t.timing.at(elapsed);
            out.push(FrameEffect {
                kind: EffectKind::Open,
                at: range.start,
                live: range,
                frozen: Vec::new(),
                prev: Vec::new(),
                geometry: [origin[0], origin[1], size[0], size[1]],
                values: values(progress, raw, elapsed, t.seed, size, size, size),
                program: None,
            });
        }
        for (id, r) in &self.effects.resize {
            let (Some(node), Some(range)) = (self.node(*id), live(*id)) else {
                continue;
            };
            let props = self.sampled(&node.props);
            let content = node.committed_size();
            let transform = self.transform(&props, content);
            let (origin, factor, _) = transform.parts();
            let size = [
                f64::from(content.w) * factor[0],
                f64::from(content.h) * factor[1],
            ];
            // The old picture fitted into the same box.
            let old = Size::from((
                r.prev.content[0].round().max(1.0) as i32,
                r.prev.content[1].round().max(1.0) as i32,
            ));
            let old_transform = self.transform(&props, old);
            let (old_origin, old_factor, old_opacity) = old_transform.parts();
            let clip = Self::clip(&props, &old_transform);
            let bounds = self.confinement(&node.props);
            let prev = r
                .prev
                .surfaces
                .iter()
                .map(|f| FrozenDraw {
                    surface: f.clone(),
                    dst: [
                        old_origin[0] + f.local[0] * old_factor[0],
                        old_origin[1] + f.local[1] * old_factor[1],
                        f.local[2] * old_factor[0],
                        f.local[3] * old_factor[1],
                    ],
                    opacity: old_opacity,
                    clip: clip.filter(|_| f.clipped),
                    bounds: bounds.filter(|_| f.confined),
                })
                .collect();
            // How far the box went, along the dimension that changes most.
            let now_box = props.size.value();
            let axis = usize::from((r.to[1] - r.from[1]).abs() > (r.to[0] - r.from[0]).abs());
            let span = r.to[axis] - r.from[axis];
            let raw = if span.abs() > 1e-9 {
                (now_box[axis] - r.from[axis]) / span
            } else {
                1.0
            };
            let scale = props.scale.value()[0];
            let elapsed = now.saturating_sub(r.start);
            out.push(FrameEffect {
                kind: EffectKind::Resize,
                at: range.start,
                live: range,
                frozen: Vec::new(),
                prev,
                geometry: [origin[0], origin[1], size[0], size[1]],
                values: values(
                    raw.clamp(0.0, 1.0),
                    raw,
                    elapsed,
                    r.seed,
                    size,
                    [r.from[0] * scale, r.from[1] * scale],
                    [r.to[0] * scale, r.to[1] * scale],
                ),
                program: None,
            });
        }
        out
    }
}

impl Scene {
    /// Windows drawn through their window shader (`scene::fx`), in this
    /// frame: shown, not opening or resizing (the animation's shader draws
    /// them then), and not covered everywhere by opaque surfaces.
    /// `time` is the shader's (`window_shader_time`): its seconds when it
    /// is animated, else 0.
    fn window_shader_effects(
        &self,
        surfaces: &[SceneSurface],
        now: Duration,
        out: &mut Vec<FrameEffect>,
    ) {
        if !self.toplevels().any(|w| w.fx.shader.is_some()) {
            return;
        }
        let occluded = super::occlusion::occluded_windows(surfaces);
        for node in self.toplevels() {
            let Some(program) = node.fx.shader else {
                continue;
            };
            if !node.is_visible()
                || occluded.contains(&node.id)
                || self.effects.open.iter().any(|(n, _)| *n == node.id)
                || self.effects.resize.iter().any(|(n, _)| *n == node.id)
            {
                continue;
            }
            let id = node.id;
            let Some(first) = surfaces.iter().position(
                |s| matches!(s.owner, Owner::Window(n) | Owner::Decoration(n) if n == id),
            ) else {
                continue;
            };
            let count = surfaces[first..]
                .iter()
                .take_while(
                    |s| matches!(s.owner, Owner::Window(n) | Owner::Decoration(n) if n == id),
                )
                .count();
            let props = self.sampled(&node.props);
            let content = node.committed_size();
            let transform = self.transform(&props, content);
            let (origin, factor, _) = transform.parts();
            let size = [
                f64::from(content.w) * factor[0],
                f64::from(content.h) * factor[1],
            ];
            let time = self
                .window_shader_time
                .get(&program)
                .map_or(0.0, |start| now.saturating_sub(*start).as_secs_f32());
            out.push(FrameEffect {
                kind: EffectKind::Window,
                at: first,
                live: first..first + count,
                frozen: Vec::new(),
                prev: Vec::new(),
                geometry: [origin[0], origin[1], size[0], size[1]],
                values: EffectValues {
                    time,
                    size: size.map(|v| v as f32),
                    size_from: size.map(|v| v as f32),
                    size_to: size.map(|v| v as f32),
                    ..Default::default()
                },
                program: Some(program),
            });
        }
    }
}

fn values(
    progress: f64,
    raw: f64,
    elapsed: Duration,
    seed: f32,
    size: [f64; 2],
    from: [f64; 2],
    to: [f64; 2],
) -> EffectValues {
    let f = |v: [f64; 2]| v.map(|x| x as f32);
    EffectValues {
        progress: progress as f32,
        progress_raw: raw as f32,
        time: elapsed.as_secs_f32(),
        seed,
        size: f(size),
        size_from: f(from),
        size_to: f(to),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timed_curve_runs_once_from_0_to_1() {
        let t = Timing {
            duration: Duration::from_millis(200),
            curve: Curve::Bezier(CubicBezier::LINEAR),
        };
        assert_eq!(t.at(Duration::ZERO), (0.0, 0.0, false));
        let (p, raw, done) = t.at(Duration::from_millis(50));
        assert!((p - 0.25).abs() < 1e-6 && (raw - 0.25).abs() < 1e-6 && !done);
        assert_eq!(t.at(Duration::from_millis(200)), (1.0, 1.0, true));
        assert_eq!(t.at(Duration::from_secs(9)), (1.0, 1.0, true));
        // A curve that overshoots: raw past 1, progress clamped.
        let back = Timing {
            duration: Duration::from_millis(100),
            curve: Curve::Bezier(CubicBezier {
                x1: 0.3,
                y1: 1.8,
                x2: 0.6,
                y2: 1.4,
            }),
        };
        let peak = (1..100)
            .map(|ms| back.at(Duration::from_millis(ms)))
            .fold((0.0, 0.0), |a: (f64, f64), (p, r, _)| {
                (a.0.max(p), a.1.max(r))
            });
        assert_eq!(peak.0, 1.0);
        assert!(peak.1 > 1.05, "{peak:?}");
    }

    #[test]
    fn a_spring_curve_settles_at_1() {
        let t = Timing {
            duration: Duration::ZERO,
            curve: Curve::Spring(Spring::DEFAULT),
        };
        let (p, _, done) = t.at(Duration::from_millis(30));
        assert!(p > 0.0 && p < 1.0 && !done);
        assert_eq!(t.at(Duration::from_secs(2)), (1.0, 1.0, true));
        let bouncy = Timing {
            duration: Duration::ZERO,
            curve: Curve::Spring(Spring {
                stiffness: 800.0,
                damping_ratio: 0.3,
            }),
        };
        assert!((1..400).any(|ms| bouncy.at(Duration::from_millis(ms)).1 > 1.1));
    }

    #[test]
    fn seeds_differ() {
        let a = seed(NodeId(1), Duration::from_millis(5));
        let b = seed(NodeId(2), Duration::from_millis(5));
        let c = seed(NodeId(1), Duration::from_millis(6));
        assert!((0.0..1.0).contains(&a) && a != b && a != c);
    }
}
