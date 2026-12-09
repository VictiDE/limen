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
//! - **minimize**, **to_workspace**: as close, from a snapshot taken when
//!   the window manager says why the window is about to be hidden;
//! - **restore**, **focus**: as open, on the live window;
//! - **workspace**: a snapshot of the output's windows (the outgoing
//!   workspace) and the live incoming one, over the output;
//! - **lock**: the lock's own surfaces, over the locked background;
//! - **unlock**: the lock's last picture over the session (`Veil`);
//! - **move**: the live window on a grid whose points lag behind the
//!   pointer on springs ([`Wobble`]);
//! - **post**: the live window, every frame it is drawn.
//!
//! The scene only keeps them; `Limen` decides whether one starts (a shader
//! for that kind, motion on), and the renderer draws them. Every effect
//! ends by [`limen_protocols::effects::MAX_DURATION_MS`] at the latest, and
//! its last frame is the plain window: nothing is drawn once it is over.

use std::time::Duration;

use smithay::utils::Size;

use super::{NodeId, Owner, Scene, SceneClip, SceneSurface};
use crate::{
    motion::{CubicBezier, Spring, target::MAX_MOTION},
    render::effects::{EffectKind, EffectValues, FrameEffect, FrozenDraw, HookValues, Snapshot},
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

/// The longest an effect runs, whatever its timing says.
pub const HARD_MAX: Duration =
    Duration::from_millis(limen_protocols::effects::MAX_DURATION_MS as u64);

/// An open or close under way.
#[derive(Debug, Clone)]
pub struct Timed {
    pub start: Duration,
    pub timing: Timing,
    pub seed: f32,
    /// Which hook draws it.
    pub kind: EffectKind,
    /// Where a minimise goes to or a restore comes from (global logical).
    pub origin: Option<[f64; 2]>,
    /// The other workspace's direction.
    pub direction: [f32; 2],
}

impl Timed {
    fn new(kind: EffectKind, id: NodeId, start: Duration, timing: Timing) -> Timed {
        Timed {
            start,
            timing,
            seed: seed(id, start),
            kind,
            origin: None,
            direction: [0.0; 2],
        }
    }

    /// Progress, raw progress and whether it is over, `now`; over at
    /// [`HARD_MAX`] whatever its timing.
    pub fn at(&self, now: Duration) -> (f64, f64, bool) {
        let elapsed = now.saturating_sub(self.start);
        let (p, raw, done) = self.timing.at(elapsed);
        (p, raw, done || elapsed >= HARD_MAX)
    }
}

/// What every hook's effect is given beyond its start: set when the
/// effects are loaded (`window_effects`).
#[derive(Debug, Clone)]
pub struct HookSetup {
    /// The look's numbers, per kind.
    pub params: [[f32; 16]; EffectKind::COUNT],
    /// A deformation's grid, per kind (`None`: a quad).
    pub grids: [Option<u32>; EffectKind::COUNT],
    /// The look's palette, linear and premultiplied.
    pub palette: [[f32; 4]; 8],
    /// move's springs.
    pub stiffness: f64,
    pub damping: f64,
    /// A post-process is drawn, and whether its time runs.
    pub post: bool,
    pub post_animated: bool,
    /// Where a minimised window goes (a taskbar's rectangle), by node.
    pub targets: Vec<(NodeId, [f64; 4])>,
}

impl Default for HookSetup {
    fn default() -> Self {
        HookSetup {
            params: [[0.0; 16]; EffectKind::COUNT],
            grids: [None; EffectKind::COUNT],
            palette: [[0.0; 4]; 8],
            stiffness: 300.0,
            damping: 0.5,
            post: false,
            post_animated: false,
            targets: Vec::new(),
        }
    }
}

/// A switch of workspace under way: the outgoing workspace's picture.
#[derive(Debug, Clone)]
pub struct Switching {
    pub timed: Timed,
    /// The output, global logical coordinates.
    pub output: [f64; 4],
    pub frozen: Vec<FrozenDraw>,
}

/// A window moved by the pointer, on springs: its grid's points lag behind
/// where the pointer takes it, more the farther they are from where it was
/// grabbed, and spring back.
#[derive(Debug, Clone)]
pub struct Wobble {
    pub grid: u32,
    /// Per point, row by row: its lag in logical pixels, and its velocity.
    pub lag: Vec<[f64; 2]>,
    pub velocity: Vec<[f64; 2]>,
    /// The window's position the last step saw.
    pub last: [f64; 2],
    /// Where it was grabbed, window coordinates.
    pub grab: [f64; 2],
    pub stepped: Duration,
    /// When the drag ended (it settles from then, for [`HARD_MAX`] at most).
    pub released: Option<Duration>,
    pub seed: f32,
    pub start: Duration,
}

impl Wobble {
    /// At rest: no point lags (by a tenth of a pixel) or moves.
    fn at_rest(&self) -> bool {
        self.lag
            .iter()
            .all(|l| l[0].abs() < 0.1 && l[1].abs() < 0.1)
            && self
                .velocity
                .iter()
                .all(|v| v[0].abs() < 1.0 && v[1].abs() < 1.0)
    }

    /// The window went by `delta` while dragged, then the springs run to
    /// `now` (fixed steps of 4 ms).
    fn step(
        &mut self,
        delta: [f64; 2],
        now: Duration,
        stiffness: f64,
        damping: f64,
        size: [f64; 2],
    ) {
        let n = self.grid as usize + 1;
        for (i, lag) in self.lag.iter_mut().enumerate() {
            let g = [
                (i % n) as f64 / (n - 1) as f64,
                (i / n) as f64 / (n - 1) as f64,
            ];
            let d = ((g[0] - self.grab[0]).powi(2) + (g[1] - self.grab[1]).powi(2)).sqrt();
            let w = (d / 1.2).clamp(0.0, 1.0);
            lag[0] -= delta[0] * w;
            lag[1] -= delta[1] * w;
        }
        let c = 2.0 * damping * stiffness.sqrt();
        let max = [size[0] * 0.4, size[1] * 0.4];
        let dt = 0.004;
        let mut t = self.stepped;
        while t + Duration::from_millis(4) <= now {
            for (lag, v) in self.lag.iter_mut().zip(&mut self.velocity) {
                for k in 0..2 {
                    let a = -stiffness * lag[k] - c * v[k];
                    v[k] += a * dt;
                    lag[k] = (lag[k] + v[k] * dt).clamp(-max[k], max[k]);
                }
            }
            t += Duration::from_millis(4);
        }
        self.stepped = t;
    }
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
    /// The window, when it stays (minimised, sent away): its leaving is
    /// not drawn while it is shown.
    pub node: Option<NodeId>,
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
    pub started: [u64; EffectKind::COUNT],
    /// The lock's picture fading out after an unlock.
    pub veil: Option<Veil>,
    /// Unlocks that faded out so (for tests and the debug state).
    pub veils: u64,
    /// Windows restored, focused (as opening: the live window).
    pub live: Vec<(NodeId, Timed)>,
    /// Switches of workspace, by output.
    pub switching: Vec<Switching>,
    /// The lock's entrance (from the first frame that shows the lock).
    pub lock_entry: Option<Timed>,
    /// The lock's entrance started for this lock.
    pub lock_entered: bool,
    /// Windows moved by the pointer, wobbling.
    pub wobbles: Vec<(NodeId, Wobble)>,
    /// What the hooks are given.
    pub setup: HookSetup,
    /// Kinds whose program is ready to draw (set by `Limen` before each
    /// frame): an effect of a kind that is not is not drawn.
    pub ready: [bool; EffectKind::COUNT],
    /// The time a post-process's time counts from.
    pub post_start: Duration,
}

impl SceneEffects {
    /// Whether an animated post-process is drawn: frames go on while it is.
    pub fn post_running(&self) -> bool {
        self.setup.post && self.setup.post_animated && self.ready[EffectKind::Post.index()]
    }

    /// Nothing under way (snapshots waiting for a resize do not count: they
    /// draw nothing).
    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
            && self.resize.is_empty()
            && self.closing.is_empty()
            && self.veil.is_none()
            && self.live.is_empty()
            && self.switching.is_empty()
            && self.lock_entry.is_none()
            && self.wobbles.is_empty()
    }

    /// Ends every animation, as motion ends on its targets.
    pub fn finish(&mut self) {
        self.open.clear();
        self.resize.clear();
        self.closing.clear();
        self.pending_resize.clear();
        self.veil = None;
        self.live.clear();
        self.switching.clear();
        self.lock_entry = None;
        self.wobbles.clear();
    }

    /// A window's animations and snapshots go (it went, or unmapped).
    pub fn forget(&mut self, id: NodeId) {
        self.open.retain(|(n, _)| *n != id);
        self.resize.retain(|(n, _)| *n != id);
        self.pending_resize.retain(|(n, _)| *n != id);
        self.live.retain(|(n, _)| *n != id);
        self.wobbles.retain(|(n, _)| *n != id);
    }

    /// How many snapshots are kept now (closing windows, resizes and their
    /// pending pictures, switches).
    pub fn snapshots(&self) -> usize {
        self.closing.len() + self.resize.len() + self.pending_resize.len() + self.switching.len()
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
        let done = |t: &Timed| t.at(now).2;
        self.effects.open.retain(|(_, t)| !done(t));
        self.effects.closing.retain(|c| !done(&c.timed));
        self.effects.live.retain(|(_, t)| !done(t));
        self.effects.switching.retain(|s| !done(&s.timed));
        if self.effects.lock_entry.as_ref().is_some_and(done) || !self.lock.is_locked() {
            self.effects.lock_entry = None;
        }
        if !self.lock.is_locked() {
            self.effects.lock_entered = false;
        }
        // A leaving window that is still shown (the update did not hide it
        // within a second) leaves no picture.
        let windows = &self.windows;
        self.effects.closing.retain(|c| {
            c.node.is_none_or(|id| {
                !(now.saturating_sub(c.timed.start) > Duration::from_secs(1)
                    && windows.iter().any(|w| w.id == id && w.is_visible()))
            })
        });
        self.advance_wobbles(now);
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
            || (self.effects.post_running() && self.windows.iter().any(|w| w.is_visible()))
    }

    /// Window `id` opens now.
    pub fn start_open(&mut self, id: NodeId, now: Duration, timing: Timing) {
        self.effects.forget(id);
        self.effects
            .open
            .push((id, Timed::new(EffectKind::Open, id, now, timing)));
        self.effects.started[EffectKind::Open.index()] += 1;
    }

    /// Window `id`, shown, is drawn through `kind`'s effect (restore,
    /// focus) for `timing`; `origin`, where a restore comes from.
    pub fn start_live(
        &mut self,
        id: NodeId,
        kind: EffectKind,
        now: Duration,
        timing: Timing,
        origin: Option<[f64; 2]>,
    ) {
        if self.effects.open.iter().any(|(n, _)| *n == id) {
            return;
        }
        self.effects.live.retain(|(n, _)| *n != id);
        let mut timed = Timed::new(kind, id, now, timing);
        timed.origin = origin;
        self.effects.live.push((id, timed));
        self.effects.started[kind.index()] += 1;
    }

    /// The switch of workspace on the output whose area is `output` is
    /// drawn through the workspace effect: the windows shown there now are
    /// kept (their snapshots, in stacking order). Returns false if nothing
    /// of them is on the GPU of `device` (the effect still runs, from an
    /// empty workspace).
    pub fn start_switch(
        &mut self,
        output: [f64; 4],
        direction: [f32; 2],
        now: Duration,
        timing: Timing,
        device: u64,
    ) -> bool {
        if self.lock.is_locked() {
            return false;
        }
        let mut frozen = Vec::new();
        let ids: Vec<NodeId> = self.stacking.clone();
        for id in ids {
            let Some(node) = self.node(id) else {
                continue;
            };
            if !node.is_visible() {
                continue;
            }
            let props = self.sampled(&node.props);
            let transform = self.transform(&props, node.committed_size());
            let (origin, factor, opacity) = transform.parts();
            let content = node.committed_size();
            let rect = [
                origin[0],
                origin[1],
                f64::from(content.w) * factor[0],
                f64::from(content.h) * factor[1],
            ];
            let w = (rect[0] + rect[2]).min(output[0] + output[2]) - rect[0].max(output[0]);
            let h = (rect[1] + rect[3]).min(output[1] + output[3]) - rect[1].max(output[1]);
            if w <= 0.0 || h <= 0.0 {
                continue;
            }
            let Some((local, content)) = self.window_local_surfaces(id) else {
                continue;
            };
            let Some(snapshot) = Snapshot::take(&local, content, device) else {
                continue;
            };
            let clip = Self::clip(&props, &transform);
            let bounds = self.confinement(&node.props);
            frozen.extend(snapshot.surfaces.iter().map(|f| FrozenDraw {
                surface: f.clone(),
                dst: [
                    origin[0] + f.local[0] * factor[0],
                    origin[1] + f.local[1] * factor[1],
                    f.local[2] * factor[0],
                    f.local[3] * factor[1],
                ],
                opacity,
                clip: clip.filter(|_| f.clipped),
                bounds: bounds.filter(|_| f.confined),
            }));
        }
        self.effects.switching.retain(|s| s.output != output);
        let mut timed = Timed::new(EffectKind::Switch, NodeId(0), now, timing);
        timed.direction = direction;
        let kept = !frozen.is_empty();
        self.effects.switching.push(Switching {
            timed,
            output,
            frozen,
        });
        self.effects.started[EffectKind::Switch.index()] += 1;
        kept
    }

    /// The lock shows: its entrance starts (once per lock).
    pub fn start_lock_entry(&mut self, now: Duration, timing: Timing) {
        if !self.lock.is_locked() || self.effects.lock_entered {
            return;
        }
        self.effects.lock_entered = true;
        self.effects.lock_entry = Some(Timed::new(EffectKind::Lock, NodeId(0), now, timing));
        self.effects.started[EffectKind::Lock.index()] += 1;
    }

    /// Steps the wobbling windows: a window dragged (its position in direct
    /// mode) gets one when `move` has an effect for it; one let go settles
    /// and goes.
    fn advance_wobbles(&mut self, now: Duration) {
        let ready = self.effects.ready[EffectKind::Move.index()];
        let bit = limen_protocols::effects::Hook::Move.bit();
        let (stiffness, damping) = (self.effects.setup.stiffness, self.effects.setup.damping);
        let grid = self.effects.setup.grids[EffectKind::Move.index()].unwrap_or(12);
        let pointer = self.pointer_hint;
        let mut wobbles = std::mem::take(&mut self.effects.wobbles);
        let mut started = 0;
        if ready && !self.lock.is_locked() {
            for node in self.toplevels() {
                let dragged =
                    node.props.direct && node.is_visible() && node.effect_hooks & bit != 0;
                if !dragged || wobbles.iter().any(|(n, _)| *n == node.id) {
                    continue;
                }
                let at = node.props.position.value();
                let size = node.committed_size();
                let grab = pointer.map_or([0.5, 0.5], |p| {
                    [
                        ((p[0] - at[0]) / f64::from(size.w.max(1))).clamp(0.0, 1.0),
                        ((p[1] - at[1]) / f64::from(size.h.max(1))).clamp(0.0, 1.0),
                    ]
                });
                let n = (grid as usize + 1).pow(2);
                wobbles.push((
                    node.id,
                    Wobble {
                        grid,
                        lag: vec![[0.0; 2]; n],
                        velocity: vec![[0.0; 2]; n],
                        last: at,
                        grab,
                        stepped: now,
                        released: None,
                        seed: seed(node.id, now),
                        start: now,
                    },
                ));
                started += 1;
            }
        }
        self.effects.started[EffectKind::Move.index()] += started;
        wobbles.retain_mut(|(id, w)| {
            let Some(node) = self.windows.iter().find(|n| n.id == *id) else {
                return false;
            };
            if !ready || !node.is_visible() {
                return false;
            }
            let at = node.props.position.value();
            let size = node.committed_size();
            let delta = [at[0] - w.last[0], at[1] - w.last[1]];
            w.last = at;
            if node.props.direct {
                w.released = None;
            } else if w.released.is_none() {
                w.released = Some(now);
            }
            w.step(
                delta,
                now,
                stiffness,
                damping,
                [f64::from(size.w), f64::from(size.h)],
            );
            match w.released {
                Some(at) => !(w.at_rest() || now.saturating_sub(at) >= HARD_MAX),
                None => true,
            }
        });
        self.effects.wobbles = wobbles;
    }

    /// Window `id`, shown now, closes: its snapshot is drawn where it is
    /// for `timing`. Returns false (nothing kept) if it was not shown or
    /// nothing of it is on the GPU.
    pub fn start_close(&mut self, id: NodeId, now: Duration, timing: Timing, device: u64) -> bool {
        self.start_leave(id, EffectKind::Close, now, timing, device, None, [0.0; 2])
    }

    /// Window `id`, shown now, leaves through `kind`'s effect (close,
    /// minimize, to_workspace): as [`Self::start_close`]; a window that
    /// stays (minimised, sent away) keeps its node.
    #[allow(clippy::too_many_arguments)]
    pub fn start_leave(
        &mut self,
        id: NodeId,
        kind: EffectKind,
        now: Duration,
        timing: Timing,
        device: u64,
        goal: Option<[f64; 2]>,
        direction: [f32; 2],
    ) -> bool {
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
        self.effects.closing.retain(|c| c.node != Some(id));
        if self.effects.closing.len() >= MAX_CLOSING {
            self.effects.closing.remove(0);
        }
        let mut timed = Timed::new(kind, id, now, timing);
        timed.origin = goal;
        timed.direction = direction;
        let node = (kind != EffectKind::Close).then_some(id);
        self.effects.closing.push(Closing {
            timed,
            snapshot,
            placement,
            above,
            node,
        });
        self.effects.started[kind.index()] += 1;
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
                seed: 0.0,
                ..Timed::new(EffectKind::Unlock, NodeId(0), now, timing)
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
        self.frame_veil_with(now, false).0
    }

    /// [`Self::frame_veil`]; with `shader`, the unlock's effect draws it:
    /// the lock's picture as it was, and the effect's values.
    pub fn frame_veil_with(
        &mut self,
        now: Duration,
        shader: bool,
    ) -> (Vec<FrozenDraw>, Option<EffectValues>) {
        let locked = self.lock.is_locked();
        let Some(veil) = self.effects.veil.as_mut().filter(|_| !locked) else {
            return (Vec::new(), None);
        };
        if veil.waiting {
            veil.waiting = false;
            veil.timed.start = now;
        }
        let (progress, raw, done) = veil.timed.at(now);
        if done {
            return (Vec::new(), None);
        }
        if shader {
            let elapsed = now.saturating_sub(veil.timed.start);
            let v = values(
                progress,
                raw,
                elapsed,
                veil.timed.seed,
                [0.0; 2],
                [0.0; 2],
                [0.0; 2],
            );
            return (veil.surfaces.clone(), Some(v));
        }
        let left = (1.0 - progress) as f32;
        (
            veil.surfaces
                .iter()
                .map(|d| FrozenDraw {
                    opacity: d.opacity * left,
                    ..d.clone()
                })
                .collect(),
            None,
        )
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
    /// time), given the frame's surfaces and its output's area (global
    /// logical): closing windows first, so that each animation's quads stay
    /// together where two go in at one place. A window is drawn through one
    /// effect at a time: a move's, then an opening's (restore, focus), a
    /// resize's, a post-process, its window shader. While the output
    /// switches workspace, its windows are drawn through the switch alone.
    pub fn frame_effects(
        &self,
        surfaces: &[SceneSurface],
        now: Duration,
        output: [f64; 4],
    ) -> Vec<FrameEffect> {
        let mut out = Vec::new();
        let fx = &self.effects;
        if self.lock.is_locked() {
            // The lock's entrance: its own surfaces, over the locked
            // background, never the session's (which is not in the frame).
            if let Some(t) = &fx.lock_entry
                && fx.ready[EffectKind::Lock.index()]
            {
                let first = surfaces.iter().position(|s| s.owner == Owner::Lock);
                if let Some(first) = first {
                    let count = surfaces[first..]
                        .iter()
                        .take_while(|s| s.owner == Owner::Lock)
                        .count();
                    let (progress, raw, _) = t.at(now);
                    let size = [output[2], output[3]];
                    out.push(FrameEffect {
                        kind: EffectKind::Lock,
                        live: first..first + count,
                        at: first,
                        frozen: Vec::new(),
                        prev: Vec::new(),
                        geometry: output,
                        values: values(
                            progress,
                            raw,
                            now.saturating_sub(t.start),
                            t.seed,
                            size,
                            size,
                            size,
                        ),
                        program: None,
                        hook: Some(self.hook_values(EffectKind::Lock, output, output, t, false)),
                    });
                }
            }
            return out;
        }
        let of_node = |owner: Owner, id: NodeId| match owner {
            Owner::Window(n) | Owner::Decoration(n) | Owner::Shell(n) | Owner::View(n) => n == id,
            _ => false,
        };
        let windowish = |owner: Owner| {
            matches!(
                owner,
                Owner::Window(_) | Owner::Decoration(_) | Owner::Shell(_) | Owner::View(_)
            )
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
        let switching = fx
            .switching
            .iter()
            .find(|s| s.output == output && fx.ready[EffectKind::Switch.index()]);
        let mut taken: Vec<NodeId> = Vec::new();
        if let Some(s) = switching {
            // Every window of the output, live: the incoming workspace.
            let first = surfaces.iter().position(|s| windowish(s.owner));
            let last = surfaces.iter().rposition(|s| windowish(s.owner));
            let (at, live) = match (first, last) {
                (Some(f), Some(l)) => (f, f..l + 1),
                _ => (top, top..top),
            };
            for s in &surfaces[live.clone()] {
                if let Owner::Window(n) | Owner::Decoration(n) = s.owner {
                    taken.push(n);
                }
            }
            let (progress, raw, _) = s.timed.at(now);
            let size = [output[2], output[3]];
            out.push(FrameEffect {
                kind: EffectKind::Switch,
                live,
                at,
                frozen: Vec::new(),
                prev: s.frozen.clone(),
                geometry: output,
                values: values(
                    progress,
                    raw,
                    now.saturating_sub(s.timed.start),
                    s.timed.seed,
                    size,
                    size,
                    size,
                ),
                program: None,
                hook: Some(self.hook_values(EffectKind::Switch, output, output, &s.timed, false)),
            });
        }
        for c in &fx.closing {
            if !fx.ready[c.timed.kind.index()] {
                continue;
            }
            // Still shown (the window manager did not hide it yet).
            if c.node
                .and_then(|id| self.node(id))
                .is_some_and(|n| n.is_visible())
            {
                continue;
            }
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
            let geometry = [p.origin[0], p.origin[1], size[0], size[1]];
            let elapsed = now.saturating_sub(c.timed.start);
            let (progress, raw, _) = c.timed.at(now);
            out.push(FrameEffect {
                kind: c.timed.kind,
                live: 0..0,
                at,
                frozen,
                prev: Vec::new(),
                geometry,
                values: values(progress, raw, elapsed, c.timed.seed, size, size, size),
                program: None,
                hook: Some(self.hook_values(c.timed.kind, geometry, output, &c.timed, false)),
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
        let placed = |node: &super::ToplevelNode| {
            let props = self.sampled(&node.props);
            let content = node.committed_size();
            let transform = self.transform(&props, content);
            let (origin, factor, _) = transform.parts();
            [
                origin[0],
                origin[1],
                f64::from(content.w) * factor[0],
                f64::from(content.h) * factor[1],
            ]
        };
        let focused = |id: NodeId| self.keyboard_window == Some(id);
        // Moves: the grid on its springs.
        for (id, w) in &fx.wobbles {
            if taken.contains(id) {
                continue;
            }
            let (Some(node), Some(range)) = (self.node(*id), live(*id)) else {
                continue;
            };
            taken.push(*id);
            let geometry = placed(node);
            let size = [geometry[2], geometry[3]];
            let timed = Timed {
                start: w.start,
                timing: Timing {
                    duration: HARD_MAX,
                    curve: Curve::Bezier(CubicBezier {
                        x1: 0.0,
                        y1: 0.0,
                        x2: 1.0,
                        y2: 1.0,
                    }),
                },
                seed: w.seed,
                kind: EffectKind::Move,
                origin: Some([
                    geometry[0] + w.grab[0] * size[0],
                    geometry[1] + w.grab[1] * size[1],
                ]),
                direction: [0.0; 2],
            };
            let lags: std::sync::Arc<[[f32; 2]]> = w
                .lag
                .iter()
                .map(|l| {
                    [
                        (l[0] / size[0].max(1.0)) as f32,
                        (l[1] / size[1].max(1.0)) as f32,
                    ]
                })
                .collect();
            let mut hook =
                self.hook_values(EffectKind::Move, geometry, output, &timed, focused(*id));
            hook.grid = Some((w.grid, lags));
            let progress = if w.released.is_some() { 1.0 } else { 0.0 };
            out.push(FrameEffect {
                kind: EffectKind::Move,
                at: range.start,
                live: range,
                frozen: Vec::new(),
                prev: Vec::new(),
                geometry,
                values: values(
                    progress,
                    progress,
                    now.saturating_sub(w.start),
                    w.seed,
                    size,
                    size,
                    size,
                ),
                program: None,
                hook: Some(hook),
            });
        }
        for (id, t) in fx.open.iter().chain(&fx.live) {
            if taken.contains(id) || !fx.ready[t.kind.index()] {
                continue;
            }
            let (Some(node), Some(range)) = (self.node(*id), live(*id)) else {
                continue;
            };
            taken.push(*id);
            let geometry = placed(node);
            let size = [geometry[2], geometry[3]];
            let elapsed = now.saturating_sub(t.start);
            let (progress, raw, _) = t.at(now);
            out.push(FrameEffect {
                kind: t.kind,
                at: range.start,
                live: range,
                frozen: Vec::new(),
                prev: Vec::new(),
                geometry,
                values: values(progress, raw, elapsed, t.seed, size, size, size),
                program: None,
                hook: Some(self.hook_values(t.kind, geometry, output, t, focused(*id))),
            });
        }
        for (id, r) in &fx.resize {
            if taken.contains(id) {
                continue;
            }
            let (Some(node), Some(range)) = (self.node(*id), live(*id)) else {
                continue;
            };
            taken.push(*id);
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
            let geometry = [origin[0], origin[1], size[0], size[1]];
            let timed = Timed {
                seed: r.seed,
                ..Timed::new(
                    EffectKind::Resize,
                    *id,
                    r.start,
                    Timing {
                        duration: HARD_MAX,
                        curve: Curve::Bezier(CubicBezier {
                            x1: 0.0,
                            y1: 0.0,
                            x2: 1.0,
                            y2: 1.0,
                        }),
                    },
                )
            };
            out.push(FrameEffect {
                kind: EffectKind::Resize,
                at: range.start,
                live: range,
                frozen: Vec::new(),
                prev,
                geometry,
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
                hook: Some(self.hook_values(
                    EffectKind::Resize,
                    geometry,
                    output,
                    &timed,
                    focused(*id),
                )),
            });
        }
        self.post_effects(surfaces, now, output, &mut taken, &mut out);
        self.window_shader_effects(surfaces, now, &taken, &mut out);
        out
    }

    /// The unlock's effect: the lock's picture as it was (`frozen`), over
    /// every surface of the frame (`at`), through the unlock's shader.
    pub fn unlock_effect(
        &self,
        frozen: Vec<FrozenDraw>,
        v: EffectValues,
        output: [f64; 4],
        at: usize,
    ) -> FrameEffect {
        let size = [output[2] as f32, output[3] as f32];
        let timed = self
            .effects
            .veil
            .as_ref()
            .map(|v| v.timed.clone())
            .unwrap_or_else(|| {
                Timed::new(
                    EffectKind::Unlock,
                    NodeId(0),
                    Duration::ZERO,
                    Timing {
                        duration: HARD_MAX,
                        curve: Curve::Bezier(CubicBezier {
                            x1: 0.0,
                            y1: 0.0,
                            x2: 1.0,
                            y2: 1.0,
                        }),
                    },
                )
            });
        FrameEffect {
            kind: EffectKind::Unlock,
            live: at..at,
            at,
            frozen,
            prev: Vec::new(),
            geometry: output,
            values: EffectValues {
                size,
                size_from: size,
                size_to: size,
                ..v
            },
            program: None,
            hook: Some(self.hook_values(EffectKind::Unlock, output, output, &timed, false)),
        }
    }

    /// A hook's values for one effect: its window (`geometry`) and output,
    /// the look's numbers and palette, where it goes to or comes from.
    fn hook_values(
        &self,
        kind: EffectKind,
        geometry: [f64; 4],
        output: [f64; 4],
        t: &Timed,
        focused: bool,
    ) -> Box<HookValues> {
        let s = &self.effects.setup;
        let f = |r: [f64; 4]| r.map(|v| v as f32);
        let centre = [
            geometry[0] + geometry[2] / 2.0,
            geometry[1] + geometry[3] / 2.0,
        ];
        let origin = t.origin.unwrap_or(match kind {
            // A minimise goes to (a restore comes from) the bottom middle
            // of the output when no taskbar said where its entry is.
            EffectKind::Minimize | EffectKind::Restore => {
                [output[0] + output[2] / 2.0, output[1] + output[3]]
            }
            _ => centre,
        });
        let reach = match kind {
            EffectKind::Post | EffectKind::Focus | EffectKind::Resize => geometry,
            _ => output,
        };
        let grid = s.grids[kind.index()].map(|n| {
            let points = (n as usize + 1).pow(2);
            (n, std::sync::Arc::from(vec![[0.0f32; 2]; points]))
        });
        Box::new(HookValues {
            focused: if focused { 1.0 } else { 0.0 },
            window: f(geometry),
            output: f(output),
            origin: [origin[0] as f32, origin[1] as f32],
            direction: t.direction,
            params: s.params[kind.index()],
            palette: s.palette,
            reach,
            grid,
        })
    }

    /// Windows drawn through the post-process every frame (`[effects.post]`
    /// of the look): shown, that hook theirs, not taken by another effect
    /// and not covered everywhere.
    fn post_effects(
        &self,
        surfaces: &[SceneSurface],
        now: Duration,
        output: [f64; 4],
        taken: &mut Vec<NodeId>,
        out: &mut Vec<FrameEffect>,
    ) {
        let fx = &self.effects;
        if !fx.setup.post || !fx.ready[EffectKind::Post.index()] {
            return;
        }
        let bit = limen_protocols::effects::Hook::Post.bit();
        let occluded = super::occlusion::occluded_windows(surfaces);
        let time = if fx.setup.post_animated {
            now.saturating_sub(fx.post_start)
        } else {
            Duration::ZERO
        };
        for node in self.toplevels() {
            let id = node.id;
            if !node.is_visible()
                || node.effect_hooks & bit == 0
                || occluded.contains(&id)
                || taken.contains(&id)
            {
                continue;
            }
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
            taken.push(id);
            let props = self.sampled(&node.props);
            let content = node.committed_size();
            let transform = self.transform(&props, content);
            let (origin, factor, _) = transform.parts();
            let size = [
                f64::from(content.w) * factor[0],
                f64::from(content.h) * factor[1],
            ];
            let geometry = [origin[0], origin[1], size[0], size[1]];
            let timed = Timed::new(
                EffectKind::Post,
                id,
                fx.post_start,
                Timing {
                    duration: HARD_MAX,
                    curve: Curve::Bezier(CubicBezier {
                        x1: 0.0,
                        y1: 0.0,
                        x2: 1.0,
                        y2: 1.0,
                    }),
                },
            );
            out.push(FrameEffect {
                kind: EffectKind::Post,
                at: first,
                live: first..first + count,
                frozen: Vec::new(),
                prev: Vec::new(),
                geometry,
                values: EffectValues {
                    progress: 1.0,
                    progress_raw: 1.0,
                    time: time.as_secs_f32(),
                    seed: timed.seed,
                    size: size.map(|v| v as f32),
                    size_from: size.map(|v| v as f32),
                    size_to: size.map(|v| v as f32),
                },
                program: None,
                hook: Some(self.hook_values(
                    EffectKind::Post,
                    geometry,
                    output,
                    &timed,
                    self.keyboard_window == Some(id),
                )),
            });
        }
    }
}

impl Scene {
    /// Windows drawn through their window shader (`scene::fx`), in this
    /// frame: shown, not taken by another effect, and not covered
    /// everywhere by opaque surfaces. `time` is the shader's
    /// (`window_shader_time`): its seconds when it is animated, else 0.
    fn window_shader_effects(
        &self,
        surfaces: &[SceneSurface],
        now: Duration,
        taken: &[NodeId],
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
            if !node.is_visible() || occluded.contains(&node.id) || taken.contains(&node.id) {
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
                hook: None,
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
