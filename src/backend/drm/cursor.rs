//! The cursor plane of an output's CRTC (`crate::cursor_plane` decides what
//! it shows).
//!
//! - **Buffers.** Two `ARGB8888` buffers of the plane's size, filled by the
//!   CPU: DRM dumb buffers (`DRM_IOCTL_MODE_CREATE_DUMB`, mapped and
//!   written; nvidia-drm documents them as a way to present, and its fbdev
//!   uses them), else GBM buffers made with `GBM_BO_USE_CURSOR |
//!   GBM_BO_USE_WRITE` and written with `gbm_bo_write`. Nothing of the GPU
//!   is involved: no Vulkan image (a LINEAR render target, which the
//!   RTX 4060 cannot export), no fence, no wait.
//! - **Size.** The plane's `SIZE_HINTS` (Linux 6.11) when it has them (the
//!   largest, which takes every picture any hint takes), else the driver's
//!   `DRM_CAP_CURSOR_WIDTH`/`HEIGHT` (64x64 if it does not say; 256x256 on
//!   NVIDIA, per its probe). The whole buffer is the plane's source and
//!   destination: cursor planes do not scale. A picture is written into its
//!   top-left corner, the rest transparent.
//! - **Which buffer.** A buffer is written only when no commit of this CRTC
//!   is pending (commits are only made then): the one the plane does not
//!   show. A picture already in a buffer is shown from there, unwritten.
//! - **When it is committed.** With the output's frames when one is drawn
//!   (in the same request: the switch between the composed cursor and the
//!   plane is one commit), else alone: a request with the cursor plane's
//!   properties only, `NONBLOCK | PAGE_FLIP_EVENT`, never while another
//!   commit of the CRTC is pending (the kernel refuses a nonblocking commit
//!   then, `EBUSY`): it waits for that page flip, and only the latest
//!   position goes ([`when_to_commit`]). A cursor-only commit is not a
//!   frame: no render, no frame callbacks, no render-time sample.
//! - **VRR.** Every commit starts a refresh on a variable-refresh display, so
//!   cursor-only commits would drive the refresh rate. While frames come
//!   (a game, a video) the cursor waits for them, up to
//!   [`VRR_CURSOR_WAIT`]; on an idle desktop it moves at once.
//! - **Refusals.** A `TEST_ONLY` commit tries the plane before it first
//!   shows anything (and after every resume); a refused test, or a commit
//!   with it that fails (`EINVAL`, `ERANGE`, `ENOSPC`), makes the plane
//!   refuse every picture until the session is resumed: the cursor is
//!   composed meanwhile.
//!
//! The decisions are pure ([`PlaneState`], [`when_to_commit`],
//! [`spare_cursor_planes`], [`buffer_size`]) and tested on made-up property
//! tables; the buffers ([`Buffer`]) need a card.

use std::time::Duration;

use smithay::reexports::{
    drm::{
        buffer::{DrmFourcc, DrmModifier, Handle as GemHandle, PlanarBuffer},
        control::{self, Device as _, FbCmd2Flags, dumbbuffer::DumbBuffer, framebuffer},
    },
    gbm,
};

use super::{
    atomic::{AtomicRequest, ObjectId, PropTable},
    kms::Card,
    planes::CursorFrame,
};
use crate::cursor_plane::{Fallback, PlaneCursor};

/// With VRR on and frames coming, the longest a moved cursor waits for the
/// next frame to carry it before it is committed alone.
pub const VRR_CURSOR_WAIT: Duration = Duration::from_millis(33);
/// With VRR on: frames committed this recently mean frames are coming.
pub const VRR_FRAMES_COMING: Duration = Duration::from_millis(100);

/// The cursor plane's buffer size: the largest of the plane's `SIZE_HINTS`
/// (`hints`; every listed size is one the plane takes), else the driver's
/// cursor size `cap`.
pub fn buffer_size(hints: &[(u32, u32)], cap: (u32, u32)) -> (u32, u32) {
    hints
        .iter()
        .copied()
        .filter(|(w, h)| *w > 0 && *h > 0)
        .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h))
        .unwrap_or(cap)
}

/// Parses a `SIZE_HINTS` blob: an array of `struct drm_plane_size_hint {
/// __u16 width; __u16 height; }`.
pub fn parse_size_hints(blob: &[u8]) -> Vec<(u32, u32)> {
    blob.as_chunks::<4>()
        .0
        .iter()
        .map(|c| {
            (
                u32::from(u16::from_ne_bytes([c[0], c[1]])),
                u32::from(u16::from_ne_bytes([c[2], c[3]])),
            )
        })
        .collect()
}

/// When a cursor-only commit is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorCommit {
    /// Nothing to commit, or the next frame or modeset carries it.
    Nothing,
    /// A commit of this CRTC is pending: at its page flip.
    AfterFlip,
    /// After this long (VRR, frames coming).
    In(Duration),
    Now,
}

/// The facts [`when_to_commit`] decides on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommitFacts {
    /// The plane is to show something else than it shows.
    pub changed: bool,
    /// The output may commit at all: driven, master, powered, no modeset
    /// due, not failing.
    pub may_commit: bool,
    /// A commit of the CRTC waits for its page flip.
    pub flip_pending: bool,
    /// `VRR_ENABLED` is on.
    pub vrr: bool,
    /// Since the last frame committed (not counting cursor-only ones).
    pub since_frame: Option<Duration>,
    /// Since the last commit of any kind.
    pub since_commit: Option<Duration>,
}

/// When the cursor plane is committed alone.
pub fn when_to_commit(f: CommitFacts) -> CursorCommit {
    if !f.changed || !f.may_commit {
        return CursorCommit::Nothing;
    }
    if f.flip_pending {
        return CursorCommit::AfterFlip;
    }
    if f.vrr && f.since_frame.is_some_and(|d| d < VRR_FRAMES_COMING) {
        let wait = VRR_CURSOR_WAIT.saturating_sub(f.since_commit.unwrap_or(Duration::MAX));
        if !wait.is_zero() {
            return CursorCommit::In(wait);
        }
    }
    CursorCommit::Now
}

/// What the plane is to show with the next commit, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prepared {
    /// The plane's frame (`None`: nothing).
    pub frame: Option<CursorFrame>,
    /// The buffer shown, and the picture to write into it first (its key)
    /// if it does not hold it yet.
    pub buffer: Option<usize>,
    pub write: Option<u64>,
}

/// One output's cursor plane: what it holds, shows and is to show. Pure.
#[derive(Debug, Clone)]
pub struct PlaneState {
    pub plane: ObjectId,
    pub crtc: ObjectId,
    /// The buffers' size.
    pub size: (u32, u32),
    fbs: [u32; 2],
    /// The picture each buffer holds (its key).
    held: [Option<u64>; 2],
    /// What the compositor asked for.
    wanted: Option<PlaneCursor>,
    /// What the last commit put on the plane: nothing, or a buffer at a
    /// position. `None`: not known (a pause, another master, a modeset
    /// that may have turned it off).
    committed: Option<Option<(usize, (i32, i32))>>,
    /// A `TEST_ONLY` commit took the plane since it was set up or the
    /// session resumed.
    pub tested: bool,
    /// Why the plane shows nothing for now (until the session resumes).
    pub refused: Option<Fallback>,
    /// A cursor-only commit waits for the pending page flip.
    pub deferred: bool,
    /// Cursor-only commits made.
    pub commits: u64,
    last_frame: Option<Duration>,
    last_commit: Option<Duration>,
}

impl PlaneState {
    pub fn new(plane: ObjectId, crtc: ObjectId, size: (u32, u32), fbs: [u32; 2]) -> Self {
        Self {
            plane,
            crtc,
            size,
            fbs,
            held: [None; 2],
            wanted: None,
            committed: None,
            tested: false,
            refused: None,
            deferred: false,
            commits: 0,
            last_frame: None,
            last_commit: None,
        }
    }

    /// What the plane is to show from the next commit on. Refused (and
    /// then nothing is shown) where it cannot.
    pub fn show(&mut self, cursor: Option<&PlaneCursor>) -> Result<(), Fallback> {
        let Some(cursor) = cursor else {
            self.wanted = None;
            return Ok(());
        };
        let refusal = if let Some(reason) = self.refused {
            Some(reason)
        } else if cursor.picture.size.0 > self.size.0
            || cursor.picture.size.1 > self.size.1
            || cursor.picture.pixels.len()
                != (cursor.picture.size.0 * cursor.picture.size.1 * 4) as usize
        {
            Some(Fallback::TooLarge)
        } else {
            None
        };
        match refusal {
            Some(reason) => {
                self.wanted = None;
                Err(reason)
            }
            None => {
                self.wanted = Some(cursor.clone());
                Ok(())
            }
        }
    }

    pub fn wanted(&self) -> Option<&PlaneCursor> {
        self.wanted.as_ref()
    }

    /// The buffer the plane shows (or may show), if any.
    fn on_screen(&self) -> Option<usize> {
        match self.committed {
            Some(Some((b, _))) => Some(b),
            _ => None,
        }
    }

    /// What the next commit sets: the wanted picture from the buffer that
    /// holds it, or written into the one the plane does not show. Only
    /// valid while no commit of the CRTC is pending.
    pub fn prepare(&self) -> Prepared {
        let Some(cursor) = &self.wanted else {
            return Prepared {
                frame: None,
                buffer: None,
                write: None,
            };
        };
        let key = cursor.picture.key;
        let shown = self.on_screen();
        let buffer = if let Some(b) = shown.filter(|&b| self.held[b] == Some(key)) {
            b
        } else if let Some(b) = (0..2).find(|&b| Some(b) != shown && self.held[b] == Some(key)) {
            b
        } else {
            // Not the one on the screen (it may be scanned out right now).
            match shown {
                Some(b) => 1 - b,
                None => 0,
            }
        };
        Prepared {
            frame: Some(CursorFrame {
                fb: self.fbs[buffer],
                size: self.size,
                position: cursor.position,
            }),
            buffer: Some(buffer),
            write: (self.held[buffer] != Some(key)).then_some(key),
        }
    }

    /// The picture `key` was written into `buffer`.
    pub fn written(&mut self, buffer: usize, key: u64) {
        self.held[buffer] = Some(key);
    }

    /// Writing into `buffer` failed: it holds nothing known.
    pub fn write_failed(&mut self, buffer: usize) {
        self.held[buffer] = None;
    }

    /// Whether the plane is to show something else than the last commit
    /// put on it.
    pub fn changed(&self) -> bool {
        let Some(committed) = self.committed else {
            return true;
        };
        match (&self.wanted, committed) {
            (None, None) => false,
            (Some(c), Some((b, position))) => {
                self.held[b] != Some(c.picture.key) || position != c.position
            }
            _ => true,
        }
    }

    /// A commit with `prepared` was taken at `now` (`frame`: an output's
    /// frame or modeset; else the plane alone).
    pub fn taken(&mut self, prepared: &Prepared, now: Duration, frame: bool) {
        self.committed = Some(prepared.buffer.zip(prepared.frame.map(|f| f.position)));
        self.deferred = false;
        self.last_commit = Some(now);
        if frame {
            self.last_frame = Some(now);
        } else {
            self.commits += 1;
        }
    }

    /// Some other commit of the CRTC was made at `now` (a frame that left
    /// the plane as it was).
    pub fn frame_committed(&mut self, now: Duration) {
        self.last_frame = Some(now);
        self.last_commit = Some(now);
    }

    /// The plane was turned off with its CRTC (power off, disable).
    pub fn turned_off(&mut self) {
        self.committed = Some(None);
        self.deferred = false;
    }

    /// What the plane shows is not known any more (the session was paused:
    /// another master may change it). The next commit sets it.
    pub fn unknown(&mut self) {
        self.committed = None;
        self.deferred = false;
    }

    /// The session is active again: what the plane shows is not known, and
    /// the driver gets another chance (a test before it shows anything).
    pub fn resume(&mut self) {
        self.unknown();
        self.tested = false;
        self.refused = None;
    }

    /// The plane takes nothing until the session resumes.
    pub fn refuse(&mut self, reason: Fallback) {
        self.refused = Some(reason);
        self.wanted = None;
    }

    /// The facts for [`when_to_commit`] at `now`.
    pub fn facts(
        &self,
        may_commit: bool,
        flip_pending: bool,
        vrr: bool,
        now: Duration,
    ) -> CommitFacts {
        CommitFacts {
            changed: self.changed(),
            may_commit,
            flip_pending,
            vrr,
            since_frame: self.last_frame.map(|t| now.saturating_sub(t)),
            since_commit: self.last_commit.map(|t| now.saturating_sub(t)),
        }
    }

    pub fn describe(&self) -> serde_json::Value {
        serde_json::json!({
            "plane": self.plane,
            "size": [self.size.0, self.size.1],
            "shown": match self.committed {
                Some(Some((b, p))) => serde_json::json!({ "buffer": b, "position": [p.0, p.1] }),
                Some(None) => serde_json::json!(null),
                None => serde_json::json!("unknown"),
            },
            "cursor_commits": self.commits,
            "deferred": self.deferred,
            "tested": self.tested,
            "refused": self.refused.map(Fallback::name),
        })
    }
}

/// A modeset turns off every plane no output's pipe holds (`build_modeset`
/// knows primary planes only): leaves the cursor planes of the other
/// outputs, `others` (plane, its CRTC), out of the request where they are
/// on their own CRTC, so a modeset of one output does not take the cursor
/// off another (nor touch that CRTC, which a pending flip would make
/// refuse the commit). One left on this pipe's CRTC (`ours`) stays off.
pub fn spare_cursor_planes(
    request: &mut AtomicRequest,
    table: &PropTable,
    ours: ObjectId,
    others: &[(ObjectId, ObjectId)],
) {
    for &(plane, crtc) in others {
        if crtc != ours && table.value(plane, "CRTC_ID") == Some(u64::from(crtc)) {
            request.remove_object(plane);
        }
    }
}

/// Whether a failed commit says the driver refuses the plane's state (as
/// opposed to the session, a busy CRTC or memory).
pub fn refuses_state(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EINVAL) | Some(libc::ERANGE) | Some(libc::ENOSPC)
    )
}

/// Copies `picture` (B, G, R, A rows of `size`, no padding) into the top
/// left of a buffer of `buffer` pixels and `pitch` bytes a row; the rest
/// transparent.
pub fn fill(dst: &mut [u8], pitch: usize, buffer: (u32, u32), picture: &[u8], size: (u32, u32)) {
    let row = size.0.min(buffer.0) as usize * 4;
    for y in 0..buffer.1 as usize {
        let line = &mut dst[y * pitch..][..buffer.0 as usize * 4];
        if y < size.1 as usize {
            line[..row].copy_from_slice(&picture[y * size.0 as usize * 4..][..row]);
            line[row..].fill(0);
        } else {
            line.fill(0);
        }
    }
}

/// How a cursor buffer was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferKind {
    Dumb,
    Gbm,
}

enum Memory {
    Dumb(DumbBuffer),
    Gbm(gbm::BufferObject<()>),
}

/// A cursor buffer and its framebuffer.
pub struct Buffer {
    memory: Memory,
    pub fb: framebuffer::Handle,
    pub size: (u32, u32),
    pitch: u32,
}

impl std::fmt::Debug for Buffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Buffer")
            .field("kind", &self.kind())
            .field("fb", &self.fb)
            .field("size", &self.size)
            .field("pitch", &self.pitch)
            .finish()
    }
}

/// An `ARGB8888` buffer without modifiers, for `ADDFB2`.
struct Linear {
    size: (u32, u32),
    handle: GemHandle,
    pitch: u32,
}

impl PlanarBuffer for Linear {
    fn size(&self) -> (u32, u32) {
        self.size
    }
    fn format(&self) -> DrmFourcc {
        DrmFourcc::Argb8888
    }
    fn modifier(&self) -> Option<DrmModifier> {
        None
    }
    fn pitches(&self) -> [u32; 4] {
        [self.pitch, 0, 0, 0]
    }
    fn handles(&self) -> [Option<GemHandle>; 4] {
        [Some(self.handle), None, None, None]
    }
    fn offsets(&self) -> [u32; 4] {
        [0; 4]
    }
}

/// A GBM cursor buffer: `GBM_BO_USE_CURSOR | GBM_BO_USE_WRITE`, `ARGB8888`.
pub fn allocate_gbm<T: std::os::fd::AsFd>(
    gbm: &gbm::Device<T>,
    size: (u32, u32),
) -> std::io::Result<gbm::BufferObject<()>> {
    gbm.create_buffer_object::<()>(
        size.0,
        size.1,
        DrmFourcc::Argb8888,
        gbm::BufferObjectFlags::CURSOR | gbm::BufferObjectFlags::WRITE,
    )
}

/// Writes a whole buffer's bytes (`pitch` a row) into a GBM cursor buffer.
pub fn write_gbm(bo: &mut gbm::BufferObject<()>, bytes: &[u8]) -> std::io::Result<()> {
    bo.write(bytes)
}

/// `LIMEN_CURSOR_BUFFER=dumb|gbm`: only that kind of cursor buffer (for
/// the supervised run); otherwise a dumb buffer, else GBM.
pub fn buffer_preference() -> Option<BufferKind> {
    match std::env::var("LIMEN_CURSOR_BUFFER").ok()?.as_str() {
        "dumb" => Some(BufferKind::Dumb),
        "gbm" => Some(BufferKind::Gbm),
        other => {
            tracing::warn!("LIMEN_CURSOR_BUFFER={other:?} is neither dumb nor gbm; ignored");
            None
        }
    }
}

impl Buffer {
    /// A cursor buffer of `size` on `card`: a dumb buffer, else a GBM one
    /// (`gbm`), with its framebuffer (only one kind with `only`). Starts
    /// transparent.
    pub fn allocate(
        card: &Card,
        gbm: Option<&gbm::Device<Card>>,
        size: (u32, u32),
        only: Option<BufferKind>,
    ) -> anyhow::Result<Self> {
        let dumb = if only == Some(BufferKind::Gbm) {
            Err(std::io::Error::other(
                "not asked for (LIMEN_CURSOR_BUFFER=gbm)",
            ))
        } else {
            card.create_dumb_buffer(size, DrmFourcc::Argb8888, 32)
        };
        let dumb_error = match dumb {
            Ok(dumb) => {
                use smithay::reexports::drm::buffer::Buffer as _;
                let linear = Linear {
                    size,
                    handle: dumb.handle(),
                    pitch: dumb.pitch(),
                };
                match card.add_planar_framebuffer(&linear, FbCmd2Flags::empty()) {
                    Ok(fb) => {
                        let mut buffer = Self {
                            pitch: dumb.pitch(),
                            memory: Memory::Dumb(dumb),
                            fb,
                            size,
                        };
                        buffer.clear(card)?;
                        return Ok(buffer);
                    }
                    Err(e) => {
                        let _ = card.destroy_dumb_buffer(dumb);
                        format!("ADDFB2 of a dumb buffer: {e}")
                    }
                }
            }
            Err(e) => format!("DRM_IOCTL_MODE_CREATE_DUMB: {e}"),
        };
        if only == Some(BufferKind::Dumb) {
            anyhow::bail!("{dumb_error}; GBM not asked for (LIMEN_CURSOR_BUFFER=dumb)");
        }
        let Some(gbm) = gbm else {
            anyhow::bail!("{dumb_error}; no GBM device");
        };
        let bo = allocate_gbm(gbm, size)
            .map_err(|e| anyhow::anyhow!("{dumb_error}; gbm_bo_create(CURSOR | WRITE): {e}"))?;
        // SAFETY: the u32 member of the handle union is the GEM handle.
        let raw = unsafe { bo.handle().u32_ };
        let handle = control::from_u32::<GemHandle>(raw)
            .ok_or_else(|| anyhow::anyhow!("{dumb_error}; the GBM buffer has no GEM handle"))?;
        let linear = Linear {
            size,
            handle,
            pitch: bo.stride(),
        };
        let fb = card
            .add_planar_framebuffer(&linear, FbCmd2Flags::empty())
            .map_err(|e| anyhow::anyhow!("{dumb_error}; ADDFB2 of a GBM cursor buffer: {e}"))?;
        let mut buffer = Self {
            pitch: bo.stride(),
            memory: Memory::Gbm(bo),
            fb,
            size,
        };
        if let Err(e) = buffer.clear(card) {
            buffer.free(card);
            return Err(e);
        }
        Ok(buffer)
    }

    pub fn kind(&self) -> BufferKind {
        match self.memory {
            Memory::Dumb(_) => BufferKind::Dumb,
            Memory::Gbm(_) => BufferKind::Gbm,
        }
    }

    fn clear(&mut self, card: &Card) -> anyhow::Result<()> {
        self.write(card, &[], (0, 0))
    }

    /// Writes `picture` (B, G, R, A rows of `size`) into the buffer's top
    /// left corner, the rest transparent.
    pub fn write(&mut self, card: &Card, picture: &[u8], size: (u32, u32)) -> anyhow::Result<()> {
        let pitch = self.pitch as usize;
        let buffer = self.size;
        match &mut self.memory {
            Memory::Dumb(dumb) => {
                let mut map = card
                    .map_dumb_buffer(dumb)
                    .map_err(|e| anyhow::anyhow!("mapping the cursor's dumb buffer: {e}"))?;
                fill(&mut map, pitch, buffer, picture, size);
            }
            Memory::Gbm(bo) => {
                let mut bytes = vec![0u8; pitch * buffer.1 as usize];
                fill(&mut bytes, pitch, buffer, picture, size);
                write_gbm(bo, &bytes)
                    .map_err(|e| anyhow::anyhow!("gbm_bo_write of the cursor: {e}"))?;
            }
        }
        Ok(())
    }

    /// Removes the framebuffer and frees the memory.
    pub fn free(self, card: &Card) {
        if let Err(e) = card.destroy_framebuffer(self.fb) {
            tracing::warn!("RMFB of the cursor buffer: {e}");
        }
        if let Memory::Dumb(dumb) = self.memory
            && let Err(e) = card.destroy_dumb_buffer(dumb)
        {
            tracing::warn!("DRM_IOCTL_MODE_DESTROY_DUMB: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;
    use crate::{
        backend::drm::{atomic::Pipe, planes},
        cursor_plane::PlanePicture,
    };

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn picture(key: u64, size: (u32, u32)) -> Rc<PlanePicture> {
        Rc::new(PlanePicture {
            key,
            size,
            pixels: vec![key as u8; (size.0 * size.1 * 4) as usize],
        })
    }

    fn cursor(key: u64, position: (i32, i32)) -> PlaneCursor {
        PlaneCursor {
            picture: picture(key, (24, 24)),
            position,
        }
    }

    const PIPE: Pipe = Pipe {
        connector: 100,
        crtc: 200,
        plane: 300,
    };
    const CURSOR: ObjectId = 301;
    const PIPE2: Pipe = Pipe {
        connector: 101,
        crtc: 201,
        plane: 302,
    };
    const CURSOR2: ObjectId = 303;

    /// Two pipes with a primary and a cursor plane each, all off.
    fn table() -> PropTable {
        let mut t = PropTable::default();
        let mut id = 1;
        for plane in [PIPE.plane, CURSOR, PIPE2.plane, CURSOR2] {
            for name in [
                "FB_ID",
                "CRTC_ID",
                "SRC_X",
                "SRC_Y",
                "SRC_W",
                "SRC_H",
                "CRTC_X",
                "CRTC_Y",
                "CRTC_W",
                "CRTC_H",
                "IN_FENCE_FD",
            ] {
                t.insert(plane, name, id, 0);
                id += 1;
            }
        }
        for (connector, crtc) in [(PIPE.connector, PIPE.crtc), (PIPE2.connector, PIPE2.crtc)] {
            t.insert(connector, "CRTC_ID", id, 0);
            t.insert(crtc, "ACTIVE", id + 1, 0);
            t.insert(crtc, "MODE_ID", id + 2, 0);
            t.insert(crtc, "VRR_ENABLED", id + 3, 0);
            id += 4;
        }
        t
    }

    /// The request a cursor-only commit makes for `prepared`.
    fn cursor_only(t: &PropTable, prepared: &Prepared) -> AtomicRequest {
        planes::build_frame(t, PIPE, None, Some((CURSOR, prepared.frame)), None).unwrap()
    }

    /// Show, move, hide: each a request with the cursor plane's properties
    /// only, the picture written once.
    #[test]
    fn show_move_and_hide_touch_the_cursor_plane_only() {
        let mut t = table();
        let mut s = PlaneState::new(CURSOR, PIPE.crtc, (256, 256), [11, 12]);
        assert!(!s.changed() || s.wanted().is_none());
        s.show(Some(&cursor(7, (100, 50)))).unwrap();
        let p = s.prepare();
        assert_eq!(p.buffer, Some(0));
        assert_eq!(p.write, Some(7), "the picture is written first");
        s.written(0, 7);
        let r = cursor_only(&t, &p);
        assert_eq!(r.get(CURSOR, "FB_ID"), Some(11));
        assert_eq!(r.get(CURSOR, "CRTC_ID"), Some(u64::from(PIPE.crtc)));
        assert_eq!(r.get(CURSOR, "CRTC_X"), Some(100));
        assert_eq!(r.get(CURSOR, "CRTC_W"), Some(256), "the whole buffer");
        assert_eq!(r.get(CURSOR, "SRC_W"), Some(256 << 16));
        assert_eq!(r.get(PIPE.plane, "FB_ID"), None, "no primary plane");
        assert_eq!(r.get(PIPE.crtc, "ACTIVE"), None);
        assert_eq!(r.len(), 10);
        t.apply(&r);
        s.taken(&p, ms(1000), false);
        assert!(!s.changed());

        // Moved, off the top-left edge: the same buffer, no write.
        s.show(Some(&cursor(7, (-5, -3)))).unwrap();
        assert!(s.changed());
        let p = s.prepare();
        assert_eq!((p.buffer, p.write), (Some(0), None));
        let r = cursor_only(&t, &p);
        assert_eq!(r.get(CURSOR, "CRTC_X"), Some(u64::from((-5i32) as u32)));
        assert_eq!(r.get(CURSOR, "CRTC_Y"), Some(u64::from((-3i32) as u32)));
        t.apply(&r);
        s.taken(&p, ms(1004), false);

        // A new picture goes into the other buffer, not the one on screen.
        s.show(Some(&cursor(8, (-5, -3)))).unwrap();
        let p = s.prepare();
        assert_eq!((p.buffer, p.write), (Some(1), Some(8)));
        s.written(1, 8);
        t.apply(&cursor_only(&t, &p));
        s.taken(&p, ms(1008), false);
        // And back: buffer 0 still holds 7, shown unwritten.
        s.show(Some(&cursor(7, (0, 0)))).unwrap();
        let p = s.prepare();
        assert_eq!((p.buffer, p.write), (Some(0), None));
        t.apply(&cursor_only(&t, &p));
        s.taken(&p, ms(1012), false);

        // Hidden: FB_ID and CRTC_ID 0, nothing else.
        s.show(None).unwrap();
        assert!(s.changed());
        let p = s.prepare();
        let r = cursor_only(&t, &p);
        assert_eq!(r.get(CURSOR, "FB_ID"), Some(0));
        assert_eq!(r.get(CURSOR, "CRTC_ID"), Some(0));
        assert_eq!(r.len(), 2);
        t.apply(&r);
        s.taken(&p, ms(1016), false);
        assert!(!s.changed());
        assert_eq!(s.commits, 5);
        // Hidden again: nothing to commit.
        s.show(None).unwrap();
        assert!(!s.changed());
    }

    #[test]
    fn a_frame_carries_the_cursor_with_the_primary_plane() {
        let t = table();
        let mut s = PlaneState::new(CURSOR, PIPE.crtc, (64, 64), [11, 12]);
        s.show(Some(&cursor(7, (10, 20)))).unwrap();
        let p = s.prepare();
        let frame = super::super::atomic::PlaneFrame::full(42, (1920, 1080));
        let r = planes::build_frame(&t, PIPE, Some(&frame), Some((CURSOR, p.frame)), None).unwrap();
        assert_eq!(r.get(PIPE.plane, "FB_ID"), Some(42));
        assert_eq!(r.get(CURSOR, "FB_ID"), Some(11));
        s.written(0, 7);
        s.taken(&p, ms(10), true);
        assert_eq!(s.commits, 0, "a frame is not a cursor-only commit");
    }

    #[test]
    fn pictures_the_plane_cannot_take_are_refused() {
        let mut s = PlaneState::new(CURSOR, PIPE.crtc, (64, 64), [11, 12]);
        let big = PlaneCursor {
            picture: picture(1, (96, 96)),
            position: (0, 0),
        };
        assert_eq!(s.show(Some(&big)), Err(Fallback::TooLarge));
        assert!(s.wanted().is_none(), "nothing shown then");
        let wide = PlaneCursor {
            picture: picture(1, (65, 10)),
            position: (0, 0),
        };
        assert_eq!(s.show(Some(&wide)), Err(Fallback::TooLarge));
        assert!(s.show(Some(&cursor(2, (0, 0)))).is_ok());
        // Refused by the driver: every picture, until a resume.
        s.refuse(Fallback::Refused);
        assert!(s.wanted().is_none());
        assert_eq!(s.show(Some(&cursor(2, (0, 0)))), Err(Fallback::Refused));
        assert_eq!(s.show(None), Ok(()), "hiding always works");
        s.resume();
        assert!(!s.tested, "tested again after a resume");
        assert!(s.show(Some(&cursor(2, (0, 0)))).is_ok());
        assert!(
            s.changed(),
            "unknown after a resume: the next commit sets it"
        );
    }

    /// While a flip is pending a nonblocking commit would get EBUSY: the
    /// cursor waits for the flip, and only its latest position goes then.
    #[test]
    fn a_pending_flip_holds_the_cursor_back_and_the_latest_position_goes() {
        let mut s = PlaneState::new(CURSOR, PIPE.crtc, (64, 64), [11, 12]);
        s.show(Some(&cursor(7, (0, 0)))).unwrap();
        let p = s.prepare();
        s.written(0, 7);
        s.taken(&p, ms(100), true);
        for x in 1..20 {
            s.show(Some(&cursor(7, (x, 0)))).unwrap();
            assert_eq!(
                when_to_commit(s.facts(true, true, false, ms(101))),
                CursorCommit::AfterFlip
            );
        }
        // The flip: one commit, at the last position.
        assert_eq!(
            when_to_commit(s.facts(true, false, false, ms(104))),
            CursorCommit::Now
        );
        let p = s.prepare();
        assert_eq!(p.frame.unwrap().position, (19, 0));
        assert_eq!(p.write, None);
        s.taken(&p, ms(104), false);
        assert_eq!(
            when_to_commit(s.facts(true, false, false, ms(105))),
            CursorCommit::Nothing
        );
        // A modeset due, the session away, failing: the next frame carries
        // it.
        s.show(Some(&cursor(7, (30, 0)))).unwrap();
        assert_eq!(
            when_to_commit(s.facts(false, false, false, ms(106))),
            CursorCommit::Nothing
        );
    }

    /// With VRR on, cursor-only commits must not drive the refresh rate:
    /// while frames come they carry the cursor (it waits for them, up to
    /// `VRR_CURSOR_WAIT`); on an idle desktop it moves at once.
    #[test]
    fn with_vrr_frames_carry_the_cursor_while_they_come() {
        let mut s = PlaneState::new(CURSOR, PIPE.crtc, (64, 64), [11, 12]);
        s.show(Some(&cursor(7, (0, 0)))).unwrap();
        let p = s.prepare();
        s.written(0, 7);
        s.taken(&p, ms(1000), true);
        s.show(Some(&cursor(7, (5, 0)))).unwrap();
        // A frame 5 ms ago (a game at 60 fps): wait for the next one.
        assert_eq!(
            when_to_commit(s.facts(true, false, true, ms(1005))),
            CursorCommit::In(ms(28))
        );
        // No frame within the wait: alone.
        assert_eq!(
            when_to_commit(s.facts(true, false, true, ms(1033))),
            CursorCommit::Now
        );
        // Without VRR: at once.
        assert_eq!(
            when_to_commit(s.facts(true, false, false, ms(1005))),
            CursorCommit::Now
        );
        // VRR on an idle desktop (no frame for a while): at once.
        assert_eq!(
            when_to_commit(s.facts(true, false, true, ms(1200))),
            CursorCommit::Now
        );
        // A frame committed meanwhile carried it: nothing left to do.
        let p = s.prepare();
        s.taken(&p, ms(1010), true);
        assert_eq!(
            when_to_commit(s.facts(true, false, true, ms(1011))),
            CursorCommit::Nothing
        );
    }

    /// VRR pacing (`clock.rs`) with cursor-only commits, simulated in 1 ms
    /// steps with the mouse moving every step: while a game's frames come
    /// (60 fps on a 144 Hz monitor) they carry the cursor and no
    /// cursor-only commit adds a refresh between them; once they stop the
    /// cursor goes alone, never more than once a mode interval (a commit
    /// waits for the previous flip); and each cursor-only flip, fed to the
    /// frame clock as the backend does, holds the next frame a mode
    /// interval after it.
    #[test]
    fn vrr_pacing_with_cursor_only_commits() {
        use super::super::clock::{FrameClock, Stamp};
        let mut clock = FrameClock::new(144_000);
        clock.set_vrr(true);
        let interval = clock.nominal_interval();
        let mut s = PlaneState::new(CURSOR, PIPE.crtc, (64, 64), [11, 12]);
        s.show(Some(&cursor(7, (0, 0)))).unwrap();
        s.written(0, 7);
        let game = Duration::from_micros(16_667);
        let game_end = ms(1500);
        let mut next_game = ms(1000);
        // The pending commit's flip time, and every flip with whether it
        // was a cursor-only one.
        let mut pending: Option<Duration> = None;
        let mut last_flip: Option<Duration> = None;
        let mut flips: Vec<(Duration, bool)> = Vec::new();
        let mut frame = 0;
        for step in 1000..2000u64 {
            let now = ms(step);
            if let Some(at) = pending
                && at <= now
            {
                pending = None;
                last_flip = Some(at);
                frame += 1;
                clock.presented_at(Stamp::Trusted(at), frame);
                if flips.last().is_some_and(|(_, alone)| *alone) {
                    // The next frame is held a mode interval after a
                    // cursor-only flip.
                    let soon = at + ms(1);
                    assert_eq!(clock.aim(soon), Some(at + interval), "at {soon:?}");
                }
            }
            // The flip of a commit made now: at once if the monitor may
            // refresh, else a mode interval after the last one.
            let flip_at = |now: Duration| last_flip.map_or(now, |l| now.max(l + interval));
            s.show(Some(&cursor(7, (step as i32 % 500, 0)))).unwrap();
            if now < game_end && now >= next_game && pending.is_none() {
                next_game += game;
                let p = s.prepare();
                s.taken(&p, now, true);
                pending = Some(flip_at(now));
                flips.push((pending.unwrap(), false));
                continue;
            }
            match when_to_commit(s.facts(true, pending.is_some(), true, now)) {
                CursorCommit::Now => {
                    let p = s.prepare();
                    s.taken(&p, now, false);
                    pending = Some(flip_at(now));
                    flips.push((pending.unwrap(), true));
                }
                CursorCommit::AfterFlip | CursorCommit::In(_) | CursorCommit::Nothing => {}
            }
        }
        let during: Vec<_> = flips.iter().filter(|(t, _)| *t < game_end).collect();
        assert!(during.len() >= 29, "{} game frames", during.len());
        assert!(
            during.iter().all(|(_, alone)| !alone),
            "a cursor-only commit between the game's frames"
        );
        let after: Vec<_> = flips
            .iter()
            .filter(|(t, _)| *t >= game_end + VRR_FRAMES_COMING)
            .collect();
        assert!(
            after.len() > 40,
            "the idle desktop's cursor moves: {}",
            after.len()
        );
        assert!(after.iter().all(|(_, alone)| *alone));
        for pair in flips.windows(2) {
            assert!(
                pair[1].0 - pair[0].0 >= interval,
                "{pair:?} outruns the mode"
            );
        }
    }

    #[test]
    fn after_a_pause_the_plane_is_set_again() {
        let mut s = PlaneState::new(CURSOR, PIPE.crtc, (64, 64), [11, 12]);
        s.show(Some(&cursor(7, (0, 0)))).unwrap();
        let p = s.prepare();
        s.written(0, 7);
        s.taken(&p, ms(1), false);
        assert!(!s.changed());
        s.unknown();
        assert!(s.changed(), "another master may have changed it");
        // The buffer still holds the picture: shown unwritten.
        let p = s.prepare();
        assert_eq!(p.write, None);
        // Turned off with the CRTC: hidden, and shown again by the next
        // commit.
        s.taken(&p, ms(2), true);
        s.turned_off();
        assert!(s.changed());
        s.show(None).unwrap();
        assert!(!s.changed());
    }

    /// A modeset of one output turns off every plane no pipe holds; the
    /// other output's cursor plane is left out of it (it shows that
    /// output's cursor), unless it sits on this pipe's CRTC.
    #[test]
    fn a_modeset_spares_the_other_outputs_cursor_plane() {
        use super::super::atomic::{KmsObjects, ModesetOptions, PlaneFrame, build_modeset};
        let mut t = table();
        // The second output is running, its cursor on its CRTC; a stale
        // cursor plane of another master's sits on ours.
        let set = |t: &mut PropTable, object, name: &str, value| {
            let id = t.get(object, name).unwrap().id;
            t.insert(object, name, id, value);
        };
        set(&mut t, PIPE2.connector, "CRTC_ID", u64::from(PIPE2.crtc));
        set(&mut t, PIPE2.crtc, "ACTIVE", 1);
        set(&mut t, PIPE2.crtc, "MODE_ID", 5);
        set(&mut t, PIPE2.plane, "FB_ID", 9);
        set(&mut t, PIPE2.plane, "CRTC_ID", u64::from(PIPE2.crtc));
        set(&mut t, CURSOR2, "FB_ID", 13);
        set(&mut t, CURSOR2, "CRTC_ID", u64::from(PIPE2.crtc));
        set(&mut t, CURSOR, "FB_ID", 77);
        set(&mut t, CURSOR, "CRTC_ID", u64::from(PIPE.crtc));
        let objects = KmsObjects {
            connectors: vec![PIPE.connector, PIPE2.connector],
            crtcs: vec![PIPE.crtc, PIPE2.crtc],
            planes: vec![PIPE.plane, CURSOR, PIPE2.plane, CURSOR2],
        };
        let mut r = build_modeset(
            &t,
            &objects,
            PIPE,
            &[PIPE2],
            1,
            &PlaneFrame::full(42, (1920, 1080)),
            ModesetOptions::default(),
        )
        .unwrap();
        assert_eq!(
            r.get(CURSOR2, "FB_ID"),
            Some(0),
            "build_modeset alone turns it off"
        );
        spare_cursor_planes(&mut r, &t, PIPE.crtc, &[(CURSOR2, PIPE2.crtc)]);
        assert_eq!(r.get(CURSOR2, "FB_ID"), None);
        assert_eq!(r.get(CURSOR2, "CRTC_ID"), None);
        assert!(
            !r.describe().contains(&format!("{CURSOR2}.")),
            "{}",
            r.describe()
        );
        // Our own stale cursor plane goes off; our modeset sets it again
        // when it shows the cursor (`set_cursor` after the modeset).
        assert_eq!(r.get(CURSOR, "FB_ID"), Some(0));
        let mut s = PlaneState::new(CURSOR, PIPE.crtc, (64, 64), [11, 12]);
        s.show(Some(&cursor(7, (3, 4)))).unwrap();
        let p = s.prepare();
        planes::set_cursor(&mut r, &t, PIPE, CURSOR, p.frame).unwrap();
        assert_eq!(r.get(CURSOR, "FB_ID"), Some(11));
        assert_eq!(r.get(CURSOR, "CRTC_ID"), Some(u64::from(PIPE.crtc)));
        // A cursor plane of the other output found on our CRTC is not
        // spared.
        set(&mut t, CURSOR2, "CRTC_ID", u64::from(PIPE.crtc));
        let mut r = build_modeset(
            &t,
            &objects,
            PIPE,
            &[PIPE2],
            1,
            &PlaneFrame::full(42, (1920, 1080)),
            ModesetOptions::default(),
        )
        .unwrap();
        spare_cursor_planes(&mut r, &t, PIPE.crtc, &[(CURSOR2, PIPE2.crtc)]);
        assert_eq!(r.get(CURSOR2, "FB_ID"), Some(0));
    }

    #[test]
    fn size_hints_and_the_cap() {
        let blob: Vec<u8> = [(64u16, 64u16), (128, 128), (256, 256)]
            .iter()
            .flat_map(|(w, h)| {
                let mut b = w.to_ne_bytes().to_vec();
                b.extend(h.to_ne_bytes());
                b
            })
            .collect();
        let hints = parse_size_hints(&blob);
        assert_eq!(hints, vec![(64, 64), (128, 128), (256, 256)]);
        assert_eq!(buffer_size(&hints, (64, 64)), (256, 256));
        assert_eq!(buffer_size(&[], (256, 256)), (256, 256));
        assert_eq!(buffer_size(&[(0, 0)], (64, 64)), (64, 64));
        assert_eq!(parse_size_hints(&[1, 0, 2]), vec![], "a short blob");
    }

    #[test]
    fn pictures_fill_the_top_left_corner() {
        let picture = [1u8, 2, 3, 4, 5, 6, 7, 8]; // 2x1
        let mut dst = vec![9u8; 4 * 16]; // 3x2 buffer, pitch 16
        fill(&mut dst, 16, (3, 2), &picture, (2, 1));
        assert_eq!(&dst[0..8], &picture);
        assert_eq!(&dst[8..12], &[0; 4], "the rest of the row transparent");
        assert_eq!(&dst[12..16], &[9; 4], "padding beyond the row untouched");
        assert_eq!(&dst[16..28], &[0; 12], "the next row transparent");
        // A clear: everything transparent.
        fill(&mut dst, 16, (3, 2), &[], (0, 0));
        assert_eq!(&dst[0..12], &[0; 12]);
    }

    #[test]
    fn which_errors_mean_the_driver_refuses() {
        assert!(refuses_state(&std::io::Error::from_raw_os_error(
            libc::EINVAL
        )));
        assert!(!refuses_state(&std::io::Error::from_raw_os_error(
            libc::EBUSY
        )));
        assert!(!refuses_state(&std::io::Error::from_raw_os_error(
            libc::EACCES
        )));
    }
}
