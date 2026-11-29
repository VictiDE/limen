//! Screen capture: frames of an output or of one window, copied into
//! clients' buffers.
//!
//! Protocols:
//!
//! - `ext-image-capture-source-v1`: capture sources for outputs
//!   (`ext_output_image_capture_source_manager_v1`) and for windows
//!   (`ext_foreign_toplevel_image_capture_source_manager_v1`, on the
//!   handles of `ext-foreign-toplevel-list-v1`, which limen offers too);
//! - `ext-image-copy-capture-v1`: sessions and frames (shm and dmabuf
//!   buffers, damage, presentation time, cursors painted in or as a cursor
//!   session of their own), in [`copy`];
//! - `wlr-screencopy-unstable-v1` (version 3), for tools that only speak it
//!   (grim before 1.5, wf-recorder, many others), on the same core, in
//!   [`screencopy`].
//!
//! What a capture shows (see `docs/capture.md`):
//!
//! - an output: the frame limen composed for it, converted from the linear
//!   working image (`Rgba16Float`) into the client's format by the present
//!   pass, the same pass that makes the output's own image. A capture of the
//!   headless output therefore equals its screenshot, byte for byte;
//! - a window: the window's surfaces and popups drawn alone (see
//!   `scene::capture`) over the background colour, in its own working
//!   image, at the output's scale, then converted the same way. Glass on a
//!   captured window is drawn as it would be on an empty desktop: it blurs
//!   and tints the background colour, never another window or the
//!   wallpaper. Frames are opaque.
//!
//! When: the first frame of a session at once (at the next output frame),
//! every later one only once the source changed (the output rendered a new
//! frame, the window's own damage tracker found a change, or the painted
//! cursor moved). Damage is reported as the whole buffer: limen's damage is
//! all or nothing for now. Copies run on the GPU and complete without
//! blocking the loop (see [`gpu`]).
//!
//! Privacy: [`Limen::capture_policy`] is the one place that says what a
//! capture may see; the session lock decides it. Every live session is
//! counted per output and per window ([`Limen::capture_counts`]), for an
//! indicator, and shown in the debug socket's `state`.

mod copy;
pub mod cursor;
pub mod gpu;
mod screencopy;
mod source;

use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::ext::image_copy_capture::v1::server::{
            ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
            ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        },
        wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        wayland_server::{DisplayHandle, backend::ClientId, protocol::wl_buffer::WlBuffer},
    },
    utils::Transform,
    wayland::foreign_toplevel_list::{ForeignToplevelHandle, ForeignToplevelListState},
};

use crate::{
    Limen,
    render::{
        Renderer,
        color::LinearRgba,
        damage::{Rect, Region},
        frame::{FrameOutcome, OutputRenderState, render_working},
    },
    scene::{NodeId, Scene},
};

use gpu::{CaptureGpu, Crop, CursorDraw, JobResult, Target, TargetError};

/// What a window's capture shows while locked: black, opaque.
const LOCKED_BLACK: LinearRgba = LinearRgba {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};

/// What captures may see. Decided in one place, [`Limen::capture_policy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapturePolicy {
    /// Outputs and windows.
    #[default]
    Everything,
    /// The session is locked: nothing but the lock surfaces. Output
    /// captures go on, since the composed frame of a locked output holds
    /// only lock surfaces (the scene's rule, see `docs/architecture.md`);
    /// window captures and their cursor sessions are paused until the lock
    /// ends.
    LockSurfacesOnly,
}

/// What a capture source is.
#[derive(Debug, Clone)]
pub enum SourceKind {
    Output(Output),
    Toplevel(NodeId),
    /// The output or window is gone, or never was: sessions on it stop.
    Gone,
}

/// Live captures per output (by name) and per window: what an indicator
/// shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureCounts {
    pub outputs: BTreeMap<String, usize>,
    pub windows: BTreeMap<NodeId, usize>,
}

impl CaptureCounts {
    pub fn is_empty(&self) -> bool {
        self.outputs.is_empty() && self.windows.is_empty()
    }
}

/// The constraints last sent to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Constraints {
    size: (u32, u32),
    dmabuf: bool,
}

/// What a session's last frame showed, to tell whether the next one is
/// due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Delivered {
    /// The output frame it was taken from (output sources).
    serial: u64,
    /// Where the painted cursor was, in buffer pixels.
    cursor: Option<[i64; 2]>,
}

/// An `ext_image_copy_capture_session_v1`.
#[derive(Debug)]
struct Session {
    resource: ExtImageCopyCaptureSessionV1,
    source: SourceKind,
    /// A cursor session's image session (`get_capture_session`).
    cursor: Option<u64>,
    paint_cursors: bool,
    sent: Option<Constraints>,
    frame: Option<u64>,
    last: Option<Delivered>,
    stopped: bool,
    /// The window drawn alone (toplevel sources).
    window: Option<OutputRenderState>,
    /// What changed in the window since the session's last frame.
    window_damage: Region,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameState {
    /// Attach and damage requests may come.
    Building,
    /// `capture` was sent; waiting for a frame that is due.
    Waiting,
    /// On the GPU.
    InFlight,
    /// `ready` or `failed` was sent.
    Done,
}

/// An `ext_image_copy_capture_frame_v1`.
#[derive(Debug)]
struct Frame {
    resource: ExtImageCopyCaptureFrameV1,
    session: u64,
    buffer: Option<WlBuffer>,
    state: FrameState,
}

/// An `ext_image_copy_capture_cursor_session_v1`.
#[derive(Debug)]
struct CursorSession {
    resource: ExtImageCopyCaptureCursorSessionV1,
    source: SourceKind,
    session: Option<u64>,
    inside: bool,
    position: Option<[i32; 2]>,
}

/// A `zwlr_screencopy_frame_v1`.
#[derive(Debug)]
struct WlrFrame {
    resource: ZwlrScreencopyFrameV1,
    client: Option<ClientId>,
    output: Output,
    /// The region, in the output's buffer pixels.
    crop: Crop,
    overlay_cursor: bool,
    buffer: Option<WlBuffer>,
    with_damage: bool,
    state: FrameState,
}

/// What a GPU job is for.
#[derive(Debug, Clone)]
enum JobTag {
    Ext { frame: u64, meta: FrameMeta },
    Wlr { frame: u64, meta: FrameMeta },
}

/// What a finished frame tells the client.
#[derive(Debug, Clone)]
struct FrameMeta {
    transform: Transform,
    time: Duration,
    /// What changed since the client's last frame, in buffer pixels: x,
    /// y, width, height.
    damage: Vec<[i32; 4]>,
}

/// Output frames whose damage is kept for captures.
const DAMAGE_HISTORY: usize = 32;

/// The whole buffer of `size` as damage.
fn whole(size: (u32, u32)) -> Vec<[i32; 4]> {
    vec![[0, 0, size.0 as i32, size.1 as i32]]
}

impl CaptureState {
    /// What changed on output `name` after its frame `since` up to frame
    /// `serial`, in its buffer pixels; all of it (`size`) when `since` is
    /// unknown or older than the history.
    fn output_damage(
        &self,
        name: &str,
        since: Option<u64>,
        serial: u64,
        size: (u32, u32),
    ) -> Region {
        let all = Region::from_rect(Rect::of_size(size));
        let (Some(since), Some(history)) = (since, self.output_damage.get(name)) else {
            return all;
        };
        if since >= serial {
            return Region::new();
        }
        // Every frame since must be in the history.
        if !(since + 1..=serial).all(|n| history.iter().any(|(s, _)| *s == n)) {
            return all;
        }
        let mut damage = Region::new();
        for (_, region) in history.iter().filter(|(s, _)| *s > since && *s <= serial) {
            damage.add_region(region);
        }
        damage.clipped(&Rect::of_size(size))
    }
}

/// Where the painted arrow at `position` (buffer pixels) may be drawn.
fn cursor_rect(position: [i64; 2], scale: f64) -> Rect {
    let (w, h) = cursor::image_size(scale);
    let reach = w.max(h) as i32 + 2;
    let (x, y) = (position[0] as i32, position[1] as i32);
    Rect::new(x - reach, y - reach, x + reach, y + reach)
}

fn rects_of(region: &Region) -> Vec<[i32; 4]> {
    region
        .rects()
        .iter()
        .map(|r| [r.x0, r.y0, r.width() as i32, r.height() as i32])
        .collect()
}

/// Capture state: the globals' objects, the toplevel list and the GPU side.
pub struct CaptureState {
    gpu: CaptureGpu<JobTag>,
    pub toplevel_list: ForeignToplevelListState,
    toplevels: HashMap<NodeId, ToplevelEntry>,
    sessions: HashMap<u64, Session>,
    frames: HashMap<u64, Frame>,
    cursor_sessions: HashMap<u64, CursorSession>,
    wlr_frames: HashMap<u64, WlrFrame>,
    /// Per client, the output frame its last `copy_with_damage` showed.
    wlr_last: HashMap<ClientId, u64>,
    /// Per client, when it last copied with wlr-screencopy (for the counts).
    wlr_active: HashMap<ClientId, (String, Instant)>,
    /// Output frames rendered so far, by output name.
    output_serial: HashMap<String, u64>,
    /// What each of the last output frames changed (its serial, and the
    /// region in the output's buffer pixels), by output name.
    output_damage: HashMap<String, std::collections::VecDeque<(u64, Region)>>,
    last_pointer: Option<[f64; 2]>,
    poll_timer: Option<RegistrationToken>,
    /// The lock as capture last saw it.
    locked: bool,
    /// Set by tests; otherwise [`Limen::capture_policy`] decides.
    forced_policy: Option<CapturePolicy>,
    next_id: u64,
}

impl std::fmt::Debug for CaptureState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureState")
            .field("gpu", &self.gpu)
            .field("sessions", &self.sessions.len())
            .field("frames", &self.frames.len())
            .field("wlr_frames", &self.wlr_frames.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct ToplevelEntry {
    handle: ForeignToplevelHandle,
    title: String,
    app_id: String,
}

/// How long a wlr-screencopy client counts as capturing after its last copy.
const WLR_ACTIVE: Duration = Duration::from_secs(1);

impl CaptureState {
    /// Creates the globals.
    pub fn new(dh: &DisplayHandle, renderer: &Renderer) -> Self {
        source::create_globals(dh);
        Self {
            gpu: CaptureGpu::new(renderer),
            toplevel_list: ForeignToplevelListState::new_with_filter::<Limen>(dh, |client| {
                !crate::protocol::security::is_restricted(client)
            }),
            toplevels: HashMap::new(),
            sessions: HashMap::new(),
            frames: HashMap::new(),
            cursor_sessions: HashMap::new(),
            wlr_frames: HashMap::new(),
            wlr_last: HashMap::new(),
            wlr_active: HashMap::new(),
            output_serial: HashMap::new(),
            output_damage: HashMap::new(),
            last_pointer: None,
            poll_timer: None,
            locked: false,
            forced_policy: None,
            next_id: 1,
        }
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Whether captures can be written into dmabufs.
    pub fn dmabuf_targets(&self) -> bool {
        self.gpu.targets.is_some()
    }

    /// Client dmabufs imported as capture targets so far.
    pub fn dmabuf_imports(&self) -> u64 {
        self.gpu.targets.as_ref().map_or(0, |t| t.imports())
    }

    /// Whether captures into `fourcc` with `modifier` are drawn through an
    /// `*_SRGB` view (the hardware encodes, exactly as for the headless
    /// output) rather than encoded by the shader; `None` if that format and
    /// modifier cannot take captures.
    pub fn dmabuf_target_srgb(&self, fourcc: u32, modifier: u64) -> Option<bool> {
        let fourcc = smithay::backend::allocator::Fourcc::try_from(fourcc).ok()?;
        let (_, m) = self
            .gpu
            .targets
            .as_ref()?
            .support
            .lookup(fourcc, modifier)?;
        Some(m.srgb)
    }

    /// Captures on the GPU now.
    pub fn in_flight(&self) -> usize {
        self.gpu.in_flight()
    }

    /// Whether a live session captures window `id` (it then gets frame
    /// callbacks every frame even while hidden).
    pub fn is_captured(&self, id: NodeId) -> bool {
        self.sessions.values().any(|s| {
            !s.stopped
                && s.cursor.is_none()
                && matches!(s.source, SourceKind::Toplevel(n) if n == id)
        })
    }

    /// The node a foreign toplevel handle names.
    fn node_for_handle(&self, handle: &ForeignToplevelHandle) -> Option<NodeId> {
        let identifier = handle.identifier();
        self.toplevels
            .iter()
            .find(|(_, e)| e.handle.identifier() == identifier)
            .map(|(id, _)| *id)
    }

    /// The `ext-foreign-toplevel-list` identifier of a window.
    pub fn toplevel_identifier(&self, id: NodeId) -> Option<String> {
        self.toplevels.get(&id).map(|e| e.handle.identifier())
    }

    fn any_waiting(&self) -> bool {
        self.frames.values().any(|f| f.state == FrameState::Waiting)
            || self
                .wlr_frames
                .values()
                .any(|f| f.state == FrameState::Waiting)
    }
}

/// What `Limen::output_due` knows about the frame just made.
pub struct FrameInfo<'a> {
    pub output: &'a Output,
    pub outcome: FrameOutcome,
    /// When the frame was made (the presentation time captures report).
    pub time: Duration,
    /// The pointer, in global logical coordinates.
    pub pointer: [f64; 2],
    /// The output's scale.
    pub scale: f64,
    pub background: LinearRgba,
    pub policy: CapturePolicy,
    /// The captured windows this output's frames serve, with the scale
    /// each is captured at: those it shows most of (or, for windows not
    /// shown, the primary output). See [`Limen::capture_windows_for`].
    pub windows: &'a [(NodeId, f64)],
}

/// Serves the frames that are due, after `output` rendered (or found
/// nothing changed). Called by `Limen::output_due` with the output's render
/// state, while the frame's working image is current.
pub fn frame_rendered(
    capture: &mut CaptureState,
    renderer: &mut Renderer,
    output_state: &OutputRenderState,
    scene: &Scene,
    info: FrameInfo<'_>,
) {
    let name = info.output.name();
    let serial = capture.output_serial.entry(name.clone()).or_insert(0);
    if info.outcome == FrameOutcome::Rendered || *serial == 0 {
        *serial += 1;
        if info.outcome == FrameOutcome::Rendered {
            let history = capture.output_damage.entry(name.clone()).or_default();
            history.push_front((*serial, output_state.last_damage().clone()));
            history.truncate(DAMAGE_HISTORY);
        }
    }
    let serial = *serial;
    if !capture.any_waiting() {
        return;
    }
    let scale = info.scale;
    let output_pointer = output_cursor(info.output, info.pointer, scale);

    let waiting: Vec<u64> = capture
        .frames
        .iter()
        .filter(|(_, f)| f.state == FrameState::Waiting)
        .map(|(id, _)| *id)
        .collect();
    for frame_id in waiting {
        let session_id = capture.frames[&frame_id].session;
        let Some(session) = capture.sessions.get(&session_id) else {
            fail_frame(
                capture,
                frame_id,
                ext_image_copy_capture_frame_v1::FailureReason::Stopped,
            );
            continue;
        };
        if session.stopped || matches!(session.source, SourceKind::Gone) {
            fail_frame(
                capture,
                frame_id,
                ext_image_copy_capture_frame_v1::FailureReason::Stopped,
            );
            continue;
        }
        if session.cursor.is_some() {
            serve_cursor_frame(capture, frame_id, session_id, scale);
            continue;
        }
        match session.source.clone() {
            SourceKind::Output(output) if output.name() == name => {
                let Some(last) = output_state.last_frame() else {
                    continue;
                };
                let cursor = session.paint_cursors.then_some(output_pointer).flatten();
                let delivered = Delivered {
                    serial,
                    cursor: cursor.map(|c| [c[0] as i64, c[1] as i64]),
                };
                if session.last.is_some_and(|l| l == delivered) {
                    continue;
                }
                // What changed since the session's last frame: the output's
                // damage, and the painted arrow where it was and is.
                let mut damage =
                    capture.output_damage(&name, session.last.map(|l| l.serial), serial, last.size);
                if let Some(l) = session.last
                    && l.cursor != delivered.cursor
                {
                    for c in [l.cursor, delivered.cursor].into_iter().flatten() {
                        damage.add(cursor_rect(c, scale));
                    }
                }
                let damage = rects_of(&damage.clipped(&Rect::of_size(last.size)));
                let meta = FrameMeta {
                    transform: output.current_transform(),
                    time: info.time,
                    damage,
                };
                start_ext_frame(
                    capture,
                    renderer,
                    frame_id,
                    last,
                    cursor.map(|position| CursorDraw {
                        position,
                        scale: scale as f32,
                    }),
                    delivered,
                    meta,
                );
            }
            SourceKind::Output(_) => {}
            SourceKind::Toplevel(node) => {
                let Some(&(_, scale)) = info.windows.iter().find(|(n, _)| *n == node) else {
                    // Another output serves it.
                    continue;
                };
                let Some((surfaces, logical)) = scene.window_alone(node) else {
                    continue;
                };
                // While locked a window's capture is black: drawn from no
                // surfaces at all over the locked background.
                let locked = info.policy == CapturePolicy::LockSurfacesOnly;
                let surfaces = if locked { Vec::new() } else { surfaces };
                let size = buffer_size(logical, scale);
                if capture.sessions[&session_id].sent.map(|c| c.size) != Some(size) {
                    // The window changed size: new constraints, and this
                    // frame's buffer no longer fits.
                    let dmabuf = capture.dmabuf_targets();
                    let session = capture.sessions.get_mut(&session_id).unwrap();
                    copy::send_constraints(session, size, dmabuf, &capture.gpu);
                    fail_frame(
                        capture,
                        frame_id,
                        ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
                    );
                    continue;
                }
                let session = capture.sessions.get_mut(&session_id).unwrap();
                let state = session
                    .window
                    .get_or_insert_with(OutputRenderState::default);
                let outcome = render_working(
                    renderer,
                    state,
                    size,
                    scale,
                    if locked {
                        LOCKED_BLACK
                    } else {
                        info.background
                    },
                    &surfaces,
                );
                if outcome == FrameOutcome::Failed {
                    // Not drawn: the window's image is not to be copied.
                    continue;
                }
                let cursor = (session.paint_cursors && !locked)
                    .then(|| window_cursor(scene, node, info.pointer, scale))
                    .flatten();
                let delivered = Delivered {
                    serial: 0,
                    cursor: cursor.map(|c| [c[0] as i64, c[1] as i64]),
                };
                if outcome == FrameOutcome::Rendered
                    && let Some(state) = session.window.as_ref()
                {
                    let changed = state.last_damage().clone();
                    session.window_damage.add_region(&changed);
                }
                let due = outcome == FrameOutcome::Rendered
                    || session.last.is_none_or(|l| l != delivered);
                if !due {
                    continue;
                }
                // What changed since the session's last frame: the window's
                // own damage, and the painted arrow where it was and is.
                let damage = match session.last {
                    None => whole(size),
                    Some(l) => {
                        let mut damage = std::mem::take(&mut session.window_damage);
                        if l.cursor != delivered.cursor {
                            for c in [l.cursor, delivered.cursor].into_iter().flatten() {
                                damage.add(cursor_rect(c, scale));
                            }
                        }
                        rects_of(&damage.clipped(&Rect::of_size(size)))
                    }
                };
                session.window_damage.clear();
                // The working image lives in the session: take what the
                // pass reads (shared handles) before borrowing the rest.
                let Some(input) = capture.sessions[&session_id]
                    .window
                    .as_ref()
                    .and_then(|state| state.last_frame())
                    .map(gpu_input)
                else {
                    continue;
                };
                let meta = FrameMeta {
                    transform: Transform::Normal,
                    time: info.time,
                    damage,
                };
                let Some(target) = target_for(capture, renderer, frame_id, size, true) else {
                    continue;
                };
                capture.gpu.submit(
                    renderer,
                    input.as_last_frame(),
                    target,
                    None,
                    cursor.map(|position| CursorDraw {
                        position,
                        scale: scale as f32,
                    }),
                    JobTag::Ext {
                        frame: frame_id,
                        meta,
                    },
                );
                started(capture, frame_id, delivered);
            }
            SourceKind::Gone => {}
        }
    }

    screencopy::serve(
        capture,
        renderer,
        output_state,
        &info,
        serial,
        output_pointer,
    );
}

/// A copy of what the present pass reads, so that the session map can be
/// borrowed again while the job is recorded.
struct GpuInput {
    size: (u32, u32),
    present_input: wgpu::BindGroup,
}

impl GpuInput {
    fn as_last_frame(&self) -> crate::render::frame::LastFrame<'_> {
        crate::render::frame::LastFrame {
            size: self.size,
            present_input: &self.present_input,
        }
    }
}

fn gpu_input(last: crate::render::frame::LastFrame<'_>) -> GpuInput {
    GpuInput {
        size: last.size,
        present_input: last.present_input.clone(),
    }
}

/// Checks the frame's buffer and makes its target; fails the frame (and
/// returns `None`) if the buffer does not fit.
fn target_for(
    capture: &mut CaptureState,
    renderer: &Renderer,
    frame_id: u64,
    size: (u32, u32),
    dmabuf_allowed: bool,
) -> Option<Target> {
    let buffer = capture.frames.get(&frame_id)?.buffer.clone()?;
    match capture
        .gpu
        .target(&renderer.gpu, &buffer, size, dmabuf_allowed)
    {
        Ok(target) => Some(target),
        Err(err) => {
            tracing::debug!("capture frame failed: {err}");
            let reason = match err {
                TargetError::Constraints(_) => {
                    ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints
                }
                TargetError::Other(_) => ext_image_copy_capture_frame_v1::FailureReason::Unknown,
            };
            fail_frame(capture, frame_id, reason);
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_ext_frame(
    capture: &mut CaptureState,
    renderer: &mut Renderer,
    frame_id: u64,
    input: crate::render::frame::LastFrame<'_>,
    cursor: Option<CursorDraw>,
    delivered: Delivered,
    meta: FrameMeta,
) {
    let Some(target) = target_for(capture, renderer, frame_id, input.size, true) else {
        return;
    };
    capture.gpu.submit(
        renderer,
        input,
        target,
        None,
        cursor,
        JobTag::Ext {
            frame: frame_id,
            meta,
        },
    );
    started(capture, frame_id, delivered);
}

fn started(capture: &mut CaptureState, frame_id: u64, delivered: Delivered) {
    if let Some(frame) = capture.frames.get_mut(&frame_id) {
        frame.state = FrameState::InFlight;
        if let Some(session) = capture.sessions.get_mut(&frame.session) {
            session.last = Some(delivered);
        }
    }
}

/// A cursor session's image: the arrow, written on the CPU at once.
fn serve_cursor_frame(capture: &mut CaptureState, frame_id: u64, session_id: u64, scale: f64) {
    let session = &capture.sessions[&session_id];
    if session.last.is_some() {
        // The image has not changed since.
        return;
    }
    let size = cursor::image_size(scale);
    let Some(buffer) = capture.frames[&frame_id].buffer.clone() else {
        return;
    };
    if let Err(err) = gpu::shm_fits(&buffer, size) {
        tracing::debug!("cursor frame failed: {err}");
        fail_frame(
            capture,
            frame_id,
            ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
        );
        return;
    }
    let pixels = cursor::arrow_argb(size, scale);
    match gpu::write_shm_pixels(&buffer, size, &pixels) {
        JobResult::Ready => {
            capture.sessions.get_mut(&session_id).unwrap().last = Some(Delivered {
                serial: 0,
                cursor: None,
            });
            let frame = capture.frames.get_mut(&frame_id).unwrap();
            frame.state = FrameState::Done;
            copy::send_ready(
                &frame.resource,
                FrameMeta {
                    transform: Transform::Normal,
                    time: now_monotonic(),
                    // The image never changes: this is the session's first
                    // frame.
                    damage: whole(size),
                },
            );
        }
        JobResult::Failed(why) => {
            tracing::debug!("cursor frame failed: {why}");
            fail_frame(
                capture,
                frame_id,
                ext_image_copy_capture_frame_v1::FailureReason::Unknown,
            );
        }
    }
}

fn fail_frame(
    capture: &mut CaptureState,
    frame_id: u64,
    reason: ext_image_copy_capture_frame_v1::FailureReason,
) {
    if let Some(frame) = capture.frames.get_mut(&frame_id) {
        frame.state = FrameState::Done;
        frame.resource.failed(reason);
        if let Some(session) = capture.sessions.get_mut(&frame.session) {
            // The client did not get this frame: the next one is due at once.
            session.last = None;
        }
    }
}

/// The buffer size of `logical` at `scale`, at least one pixel each way.
fn buffer_size(
    logical: smithay::utils::Size<i32, smithay::utils::Logical>,
    scale: f64,
) -> (u32, u32) {
    // A window's geometry is its client's to say (or the box of its
    // subsurfaces, which may sit near the ends of i32): a capture is no
    // larger than an image every device can make.
    let edge = |v: i32| ((f64::from(v) * scale).round() as u32).clamp(1, MAX_CAPTURE_EDGE);
    (edge(logical.w), edge(logical.h))
}

/// The largest side of a window capture (wgpu's guaranteed texture size).
pub const MAX_CAPTURE_EDGE: u32 = 16384;

/// The pointer in `output`'s buffer pixels (the mode's orientation), if it
/// is on the output.
fn output_cursor(output: &Output, pointer: [f64; 2], scale: f64) -> Option<[f64; 2]> {
    let size = output.current_mode()?.size;
    let upright = output.current_transform().transform_size(size);
    let loc = output.current_location();
    let p = [
        (pointer[0] - f64::from(loc.x)) * scale,
        (pointer[1] - f64::from(loc.y)) * scale,
    ];
    let inside =
        p[0] >= 0.0 && p[1] >= 0.0 && p[0] < f64::from(upright.w) && p[1] < f64::from(upright.h);
    inside.then(|| output_buffer_point(output, pointer, scale))
}

/// A global point in `output`'s buffer pixels (the mode's orientation),
/// inside the output or not.
fn output_buffer_point(output: &Output, pointer: [f64; 2], scale: f64) -> [f64; 2] {
    let size = output.current_mode().map(|m| m.size).unwrap_or_default();
    let upright = output.current_transform().transform_size(size);
    let loc = output.current_location();
    let p = [
        (pointer[0] - f64::from(loc.x)) * scale,
        (pointer[1] - f64::from(loc.y)) * scale,
    ];
    let area: smithay::utils::Size<f64, smithay::utils::Logical> =
        (f64::from(upright.w), f64::from(upright.h)).into();
    let q = output
        .current_transform()
        .transform_point_in(smithay::utils::Point::from((p[0], p[1])), &area);
    [q.x, q.y]
}

/// The pointer in a captured window's buffer pixels, if the window is
/// shown and the pointer is over it.
fn window_cursor(scene: &Scene, node: NodeId, pointer: [f64; 2], scale: f64) -> Option<[f64; 2]> {
    let local = window_local(scene, node, pointer)?;
    let size = scene.node(node)?.committed_size();
    let inside = local[0] >= 0.0
        && local[1] >= 0.0
        && local[0] < f64::from(size.w)
        && local[1] < f64::from(size.h);
    inside.then_some([local[0] * scale, local[1] * scale])
}

/// The pointer in a window's logical coordinates (origin: its geometry's
/// corner), undoing the window manager's placement; `None` if the window
/// is not shown.
fn window_local(scene: &Scene, node: NodeId, pointer: [f64; 2]) -> Option<[f64; 2]> {
    let node = scene.node(node)?;
    if !node.is_visible() {
        return None;
    }
    let content = node.committed_size();
    let (position, size) = node.props.current_box(content);
    let s = node.props.scale.value()[0];
    let factor = |b: f64, c: i32| if c > 0 { b / f64::from(c) * s } else { s };
    let (fx, fy) = (factor(size[0], content.w), factor(size[1], content.h));
    if fx <= 0.0 || fy <= 0.0 {
        return None;
    }
    Some([
        (pointer[0] - position[0].round()) / fx,
        (pointer[1] - position[1].round()) / fy,
    ])
}

/// Now, on the clock presentation times are on (`CLOCK_MONOTONIC`).
fn now_monotonic() -> Duration {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

impl Limen {
    /// What captures may see now: the one seam between capture and the
    /// session lock. [`CapturePolicy::LockSurfacesOnly`] from the moment a
    /// lock is asked for until a valid unlock (`scene.lock`), whatever a
    /// test forced.
    pub fn capture_policy(&self) -> CapturePolicy {
        if self.scene.lock.is_locked() {
            return CapturePolicy::LockSurfacesOnly;
        }
        self.capture.forced_policy.unwrap_or_default()
    }

    /// For tests: makes [`Self::capture_policy`] return `policy` while the
    /// session is not locked (`None`: decide normally).
    pub fn force_capture_policy(&mut self, policy: Option<CapturePolicy>) {
        self.capture.forced_policy = policy;
        self.capture_poll();
        self.schedule_frame();
    }

    /// The lock started or ended. On lock, nothing captured before it may
    /// still leave: every capture on the GPU is cancelled (a shm result is
    /// never written, a dmabuf is overwritten with black after the copy)
    /// and its frame fails; the next frame of every session is due at once
    /// and shows the lock (outputs) or black (windows). Windows' glass
    /// images are dropped either way.
    fn capture_lock_changed(&mut self, locked: bool) {
        tracing::debug!(locked, "capture follows the session lock");
        if locked {
            for tag in self.capture.gpu.cancel_all(&mut self.renderer) {
                match tag {
                    JobTag::Ext { frame, .. } => fail_frame(
                        &mut self.capture,
                        frame,
                        ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                    ),
                    JobTag::Wlr { frame, .. } => screencopy::cancel_frame(&mut self.capture, frame),
                }
            }
        }
        for session in self.capture.sessions.values_mut() {
            // A fresh render state: the window's working and glass images
            // from before go.
            session.window = None;
            session.last = None;
        }
        self.capture.wlr_last.clear();
        self.schedule_frame();
    }

    /// Live captures per output and per window: sessions that have not
    /// stopped (cursor sessions included), and wlr-screencopy clients that
    /// copied within the last second.
    pub fn capture_counts(&self) -> CaptureCounts {
        let mut counts = CaptureCounts::default();
        let mut add = |source: &SourceKind| match source {
            SourceKind::Output(output) => *counts.outputs.entry(output.name()).or_default() += 1,
            SourceKind::Toplevel(id) => *counts.windows.entry(*id).or_default() += 1,
            SourceKind::Gone => {}
        };
        for session in self.capture.sessions.values() {
            if !session.stopped && session.cursor.is_none() {
                add(&session.source);
            }
        }
        for cursor in self.capture.cursor_sessions.values() {
            add(&cursor.source);
        }
        let now = Instant::now();
        for (output, at) in self.capture.wlr_active.values() {
            if now.duration_since(*at) < WLR_ACTIVE {
                *counts.outputs.entry(output.clone()).or_default() += 1;
            }
        }
        counts
    }

    /// The capture part of the debug socket's `state`.
    pub fn capture_json(&self) -> serde_json::Value {
        let counts = self.capture_counts();
        serde_json::json!({
            "outputs": counts.outputs,
            "windows": counts
                .windows
                .iter()
                .map(|(id, n)| (id.0.to_string(), *n))
                .collect::<BTreeMap<_, _>>(),
            "in_flight": self.capture.in_flight(),
            "dmabuf": self.capture.dmabuf_targets(),
        })
    }

    /// Call after every dispatch: keeps the toplevel list and the sessions'
    /// constraints in step with the scene, moves cursor sessions with the
    /// pointer, and hands out finished frames.
    pub fn capture_after_dispatch(&mut self) {
        source::sync_toplevels(self);
        self.capture_refresh_sessions();
        self.capture_track_pointer();
        self.capture_poll();
        self.capture
            .wlr_active
            .retain(|_, (_, at)| at.elapsed() < WLR_ACTIVE * 10);
        let dh = &self.display_handle;
        self.capture
            .wlr_last
            .retain(|client, _| dh.backend_handle().get_client_data(client.clone()).is_ok());
    }

    /// Resends constraints of window sessions whose window changed size,
    /// and stops sessions whose source went away.
    fn capture_refresh_sessions(&mut self) {
        let dmabuf = self.capture.dmabuf_targets();
        let mut stop = Vec::new();
        let scales: HashMap<NodeId, f64> = self
            .capture
            .sessions
            .values()
            .filter_map(|s| match s.source {
                SourceKind::Toplevel(node) => Some((node, self.window_scale(node))),
                _ => None,
            })
            .collect();
        for (id, session) in &mut self.capture.sessions {
            if session.stopped || session.cursor.is_some() {
                continue;
            }
            match &session.source {
                SourceKind::Toplevel(node) => match self.scene.window_alone(*node) {
                    Some((_, logical)) => {
                        let scale = scales.get(node).copied().unwrap_or(1.0);
                        let size = buffer_size(logical, scale);
                        if session.sent.map(|c| c.size) != Some(size) {
                            copy::send_constraints(session, size, dmabuf, &self.capture.gpu);
                        }
                    }
                    None => stop.push(*id),
                },
                SourceKind::Gone => stop.push(*id),
                SourceKind::Output(output) => {
                    if !self.scene.has_output(output) {
                        stop.push(*id);
                    } else if let Some(mode) = output.current_mode() {
                        // A new mode: new constraints.
                        let size = (mode.size.w.max(1) as u32, mode.size.h.max(1) as u32);
                        if session.sent.is_some_and(|c| c.size != size) {
                            copy::send_constraints(session, size, dmabuf, &self.capture.gpu);
                        }
                    }
                }
            }
        }
        for id in stop {
            copy::stop_session(&mut self.capture, id);
        }
    }

    /// The captured windows whose frames `output` serves, and the scale of
    /// each (see [`FrameInfo::windows`]).
    pub(crate) fn capture_windows_for(&self, output: &Output) -> Vec<(NodeId, f64)> {
        let primary = self.scene.primary_output();
        let mut nodes: Vec<NodeId> = self
            .capture
            .sessions
            .values()
            .filter_map(|s| match s.source {
                SourceKind::Toplevel(node) if !s.stopped => Some(node),
                _ => None,
            })
            .collect();
        nodes.sort();
        nodes.dedup();
        nodes
            .into_iter()
            .filter(|node| {
                let on = self
                    .scene
                    .node(*node)
                    .filter(|n| n.is_visible())
                    .and_then(|n| self.scene.output_for_rect(crate::state::node_rect(n)))
                    .or(primary);
                on == Some(output)
            })
            .map(|node| (node, self.window_scale(node)))
            .collect()
    }

    /// The scale a window is captured at: the highest of the outputs it is
    /// on (as it is asked to draw at, `protocol::surface`), else the primary
    /// output's.
    pub(crate) fn window_scale(&self, node: NodeId) -> f64 {
        let on = self
            .scene
            .node(node)
            .filter(|n| n.is_visible())
            .map(|n| self.scene.outputs_for_rect(crate::state::node_rect(n)))
            .unwrap_or_default();
        on.iter()
            .map(|o| o.current_scale().fractional_scale())
            .reduce(f64::max)
            .or_else(|| {
                self.scene
                    .primary_output()
                    .map(|o| o.current_scale().fractional_scale())
            })
            .unwrap_or(1.0)
    }

    /// `output` left the layout: its sessions stop (`stopped`, a waiting
    /// frame fails with `stopped`), its cursor sessions are told the cursor
    /// left, and its waiting wlr-screencopy frames fail.
    pub(crate) fn capture_output_removed(&mut self, output: &Output) {
        let ids: Vec<u64> = self
            .capture
            .sessions
            .iter()
            .filter(|(_, s)| matches!(&s.source, SourceKind::Output(o) if o == output))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            copy::stop_session(&mut self.capture, id);
        }
        for cursor in self.capture.cursor_sessions.values_mut() {
            if matches!(&cursor.source, SourceKind::Output(o) if o == output) {
                copy::update_cursor_session(cursor, None, (0.0, 0.0), (0, 0));
                cursor.source = SourceKind::Gone;
            }
        }
        for frame in self.capture.wlr_frames.values_mut() {
            if &frame.output == output
                && matches!(frame.state, FrameState::Waiting | FrameState::Building)
            {
                frame.state = FrameState::Done;
                frame.resource.failed();
            }
        }
        self.capture.output_serial.remove(&output.name());
    }

    /// Sends cursor sessions where the pointer is, and asks for a frame
    /// when a painted cursor moved under a waiting frame.
    fn capture_track_pointer(&mut self) {
        let pointer = self.input.pointer;
        let moved = self.capture.last_pointer != Some(pointer);
        self.capture.last_pointer = Some(pointer);
        // Positions are worked out after every dispatch while cursor
        // sessions exist (a window may move under a still pointer); events
        // go out only when something changed.
        let paused = self.capture_policy() == CapturePolicy::LockSurfacesOnly;
        let scales: HashMap<NodeId, f64> = self
            .capture
            .cursor_sessions
            .values()
            .filter_map(|s| match s.source {
                SourceKind::Toplevel(node) => Some((node, self.window_scale(node))),
                _ => None,
            })
            .collect();
        for cursor in self.capture.cursor_sessions.values_mut() {
            let scale = match &cursor.source {
                SourceKind::Output(output) => output.current_scale().fractional_scale(),
                SourceKind::Toplevel(node) => scales.get(node).copied().unwrap_or(1.0),
                SourceKind::Gone => 1.0,
            };
            let image = cursor::image_size(scale);
            let (position, area) = match &cursor.source {
                // While locked an output's cursor session hears no
                // position either: where the pointer is over the lock (a
                // PIN pad) is not the capture's.
                SourceKind::Output(output) if !paused => {
                    let size = output.current_mode().map(|m| m.size).unwrap_or_default();
                    let position = output_buffer_point(output, pointer, scale);
                    (Some(position), (f64::from(size.w), f64::from(size.h)))
                }
                SourceKind::Toplevel(node) if !paused => {
                    let size = self
                        .scene
                        .node(*node)
                        .map(|n| n.committed_size())
                        .unwrap_or_default();
                    (
                        window_local(&self.scene, *node, pointer)
                            .map(|l| [l[0] * scale, l[1] * scale]),
                        (f64::from(size.w) * scale, f64::from(size.h) * scale),
                    )
                }
                _ => (None, (0.0, 0.0)),
            };
            copy::update_cursor_session(cursor, position, area, image);
        }
        if !moved {
            return;
        }
        let painted_waiting = self.capture.frames.values().any(|f| {
            f.state == FrameState::Waiting
                && self
                    .capture
                    .sessions
                    .get(&f.session)
                    .is_some_and(|s| s.paint_cursors)
        }) || self
            .capture
            .wlr_frames
            .values()
            .any(|f| f.state == FrameState::Waiting && f.overlay_cursor);
        if painted_waiting {
            self.schedule_frame();
        }
    }

    /// Hands out the captures the GPU has finished; keeps a 1 ms timer
    /// polling while any are in flight.
    pub fn capture_poll(&mut self) {
        // Before anything is handed out: did the lock start since?
        let locked = self.capture_policy() == CapturePolicy::LockSurfacesOnly;
        if locked != self.capture.locked {
            self.capture.locked = locked;
            self.capture_lock_changed(locked);
        }
        let finished = self.capture.gpu.poll(&self.renderer.gpu);
        self.capture_finish(finished);
        if self.capture.gpu.in_flight() == 0 || self.capture.poll_timer.is_some() {
            return;
        }
        let timer = Timer::from_duration(Duration::from_millis(1));
        let token = self.loop_handle.insert_source(timer, |_, _, state| {
            state.capture.poll_timer = None;
            state.capture_poll();
            if let Err(err) = state.display_handle.flush_clients() {
                tracing::warn!("flushing clients: {err}");
            }
            TimeoutAction::Drop
        });
        match token {
            Ok(token) => self.capture.poll_timer = Some(token),
            Err(err) => tracing::error!("cannot insert the capture poll timer: {err}"),
        }
    }

    /// Hands finished (or failed) captures to their clients.
    fn capture_finish(&mut self, finished: Vec<(JobTag, JobResult)>) {
        for (tag, result) in finished {
            match tag {
                JobTag::Ext { frame, meta } => {
                    copy::finish_frame(&mut self.capture, frame, meta, result)
                }
                JobTag::Wlr { frame, meta } => {
                    screencopy::finish_frame(&mut self.capture, frame, meta, result)
                }
            }
        }
    }

    /// The GPU device was replaced (`crate::gpu_loss`): captures in flight
    /// fail (their clients may retry), and what was made on the old device
    /// is made again on the new one when next needed.
    pub(crate) fn capture_device_replaced(&mut self) {
        let abandoned = self.capture.gpu.abandon();
        self.capture_finish(abandoned);
        self.capture.gpu = CaptureGpu::new(&self.renderer);
        for session in self.capture.sessions.values_mut() {
            session.window = None;
        }
    }
}
