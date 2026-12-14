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
//! counted per output and per window ([`Limen::capture_counts`]), and shown
//! in the debug socket's `state`. What the person at the screen is shown
//! is [`Limen::capture_shared`]: the captures of whole outputs and of
//! single windows, one per client and source, of both protocols, each
//! counted from the moment it is asked for until [`SHOWN_AFTER`] after it
//! ended, so a single screenshot is seen too; told to the window manager as
//! `limen_window_manager_v1.screen_capture` (capability `capture_state`).
//! Not counted: limen's own debug socket (off unless asked for: tests) and
//! `limen_screen_colour_v1` (8 × 8 averages, which the shell shows as its
//! own indicator). X11 programs that read other X11 windows through the
//! X server never reach limen at all.
//!
//! Secret windows (`limen.toml` `[capture] hide_secret`, on by default):
//! a window the window manager marked secret (`limen_window_v1.set_secret`:
//! metator marks the well-known password managers and what its rules say)
//! or a password, polkit or secret prompt by its app id is a plain plate
//! (sRGB 46 grey) in every capture, never on the screen: in a capture of
//! an output, where its surfaces were drawn ([`CaptureState::note_secret`],
//! its closing and resizing pictures included, and glass that read them,
//! as screen colour blanks them); a capture of the window itself is all
//! plate. A frame that draws a secret window away from its place (an
//! animation that is not its own shader) or the lock's fading picture
//! while a secret window is about is a plate whole. The pointer is drawn
//! over the plates; the frames' sizes and timing are unchanged.

mod copy;
pub mod cursor;
pub mod gpu;
mod screencopy;
mod source;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use smithay::reexports::wayland_server::backend::ObjectId;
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

/// What a secret window's capture shows: a plain plate, as the present
/// pass draws one over a secret window's place in an output's capture
/// (`PLATE` in present.wgsl, sRGB 46).
const PLATE: LinearRgba = LinearRgba {
    r: 0.0273,
    g: 0.0273,
    b: 0.0273,
    a: 1.0,
};

/// Whether what `owner` draws is a secret window's: one the window manager
/// marked secret (`limen_window_v1.set_secret`; metator marks the
/// password managers and what `[[rules]]` say), or a password, polkit or
/// secret prompt by its app id. Its decorations and views count with it.
pub fn secret_owner(scene: &Scene, owner: crate::scene::Owner) -> bool {
    use crate::scene::Owner;
    let node = |id: NodeId| {
        scene.node(id).is_some_and(|n| {
            n.secret
                || n.app_id()
                    .is_some_and(|a| victi_config::plugin::keys::protected_app(&a))
        })
    };
    match owner {
        Owner::Window(id) | Owner::Decoration(id) => node(id),
        Owner::View(view) => scene.view(view).is_none_or(|v| node(v.window)),
        _ => false,
    }
}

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

/// Live captures per output (by name) and per window, every session of
/// each (cursor sessions too): the debug socket's.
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

/// How long a capture goes on counting for the person after it ended
/// ([`Limen::capture_shared`]): a screenshot, which ends within a frame or
/// two, is shown that long, long enough to be seen.
pub const SHOWN_AFTER: Duration = Duration::from_secs(3);

/// What a capture is of, for [`Limen::capture_shared`]: a whole output (a
/// region of one counts as the output), or one window.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Shared {
    Output(String),
    Window(NodeId),
}

/// One client capturing one source.
type SharedKey = (Option<ClientId>, Shared);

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
    /// The painted cursor: its picture and where it was, in the buffer's
    /// pixels (x0, y0, x1, y1).
    cursor: Option<(u64, [i32; 4])>,
}

/// The screen's cursor as a capture paints it: laid over the frame by the
/// present pass at `rect` of the source's working image (see
/// `render::frame::present_cursor`), and what that is in the buffer.
struct Painted {
    draw: CursorDraw,
    delivered: (u64, [i32; 4]),
}

/// The scale of a session's source (an output's, or a captured window's
/// as last worked out; 1 when gone).
fn session_scale(session: &Session) -> f64 {
    match &session.source {
        SourceKind::Output(output) => output.current_scale().fractional_scale(),
        SourceKind::Toplevel(_) => session.scale,
        SourceKind::Gone => 1.0,
    }
}

/// A number for the picture a cursor shows (for telling frames apart).
fn picture_key(contents: &crate::render::import::ImportedFrom) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    contents.buffer.hash(&mut hasher);
    format!("{:?}", contents.commit).hash(&mut hasher);
    hasher.finish()
}

/// The cursor `cursor` (global logical coordinates, or a window's own)
/// painted into a frame of `view` whose buffer, in the mode's orientation,
/// is `size`.
fn painted(
    cursor: &crate::cursor::CursorDraw,
    view: &crate::render::frame::FrameView,
    size: (u32, u32),
) -> Painted {
    let offset = [f64::from(view.pad[0]), f64::from(view.pad[1])];
    let draw = crate::render::frame::present_cursor(cursor, view, offset);
    // In the upright frame, then turned as the buffer is.
    let local = Rect::new(
        draw.rect[0].floor() as i32 - view.pad[0] as i32,
        draw.rect[1].floor() as i32 - view.pad[1] as i32,
        draw.rect[2].ceil() as i32 - view.pad[0] as i32,
        draw.rect[3].ceil() as i32 - view.pad[1] as i32,
    );
    let upright = {
        let s = view.transform.transform_size(
            smithay::utils::Size::<u32, smithay::utils::Logical>::from(size),
        );
        (s.w, s.h)
    };
    let clipped = local
        .intersect(&Rect::of_size(upright))
        .map(|r| crate::output::frame_rect(view.transform, r, upright))
        .unwrap_or_default();
    Painted {
        draw,
        delivered: (
            picture_key(&cursor.contents),
            [clipped.x0, clipped.y0, clipped.x1, clipped.y1],
        ),
    }
}

/// An `ext_image_copy_capture_session_v1`.
#[derive(Debug)]
struct Session {
    resource: ExtImageCopyCaptureSessionV1,
    /// Its client, for [`Limen::capture_shared`] (one capture per client
    /// and source).
    client: Option<ClientId>,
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
    /// The scale a window source is captured at, as last worked out.
    scale: f64,
    /// Frames it has asked for (counted up to 2: a session that asks for
    /// a frame after its first is a cast, not a screenshot). Asked, not
    /// delivered: a window that does not change gets no second frame, and
    /// is shared all the same (a document shown in a call).
    asked: u8,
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
    /// The hotspot last sent.
    hotspot: Option<(i32, i32)>,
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

/// Where a painted cursor was drawn (`Delivered::cursor`), grown by a
/// pixel of filtering.
fn cursor_rect(cursor: (u64, [i32; 4])) -> Rect {
    let [x0, y0, x1, y1] = cursor.1;
    Rect::new(x0, y0, x1, y1).grow(1)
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
    /// The screen's cursor for cursor sessions, by the scale of their
    /// source (its bits), as of the last dispatch; `None` while hidden.
    pictures: Vec<(u64, Option<cursor::Picture>)>,
    poll_timer: Option<RegistrationToken>,
    /// The lock as capture last saw it.
    locked: bool,
    /// Set by tests; otherwise [`Limen::capture_policy`] decides.
    forced_policy: Option<CapturePolicy>,
    next_id: u64,
    /// `limen.toml`'s `[capture] hide_secret`: secret windows as plates.
    pub hide_secret: bool,
    /// Per output, the surfaces of secret windows its last frame drew
    /// (their closing and resizing pictures included): shown as plates.
    secret_surfaces: HashMap<String, HashSet<ObjectId>>,
    /// Each capture as last seen live ([`Limen::capture_shared`]): it
    /// counts until `shown_after` past that.
    shared_seen: HashMap<SharedKey, Instant>,
    /// How long a capture counts after it ended: [`SHOWN_AFTER`] (tests
    /// shorten it).
    pub shown_after: Duration,
    /// Wakes the loop when the next ended capture stops counting, and when.
    shared_timer: Option<(RegistrationToken, Instant)>,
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
    /// Whether any capture session (of an output, a window, the cursor)
    /// is running: they follow the pointer after every dispatch.
    pub fn has_sessions(&self) -> bool {
        !self.sessions.is_empty() || !self.cursor_sessions.is_empty()
    }

    /// Creates the globals.
    pub fn new(dh: &DisplayHandle, renderer: &Renderer) -> Self {
        source::create_globals(dh);
        Self {
            gpu: CaptureGpu::new(renderer),
            toplevel_list: ForeignToplevelListState::new_with_filter::<Limen>(dh, |client| {
                crate::protocol::security::may_see(client, "ext_foreign_toplevel_list_v1")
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
            pictures: Vec::new(),
            poll_timer: None,
            locked: false,
            forced_policy: None,
            next_id: 1,
            hide_secret: true,
            secret_surfaces: HashMap::new(),
            shared_seen: HashMap::new(),
            shown_after: SHOWN_AFTER,
            shared_timer: None,
        }
    }

    /// The captures live now: every session of an output or a window that
    /// has not stopped (not a cursor session, which carries only the
    /// pointer), and every wlr-screencopy frame not yet handed over.
    fn shared_live(&self) -> HashSet<SharedKey> {
        let sessions = self.sessions.values().filter_map(|s| {
            if s.stopped || s.cursor.is_some() {
                return None;
            }
            let of = match &s.source {
                SourceKind::Output(output) => Shared::Output(output.name()),
                SourceKind::Toplevel(node) => Shared::Window(*node),
                SourceKind::Gone => return None,
            };
            Some((s.client.clone(), of))
        });
        let frames = self
            .wlr_frames
            .values()
            .filter(|f| f.state != FrameState::Done)
            .map(|f| (f.client.clone(), Shared::Output(f.output.name())));
        sessions.chain(frames).collect()
    }

    /// Notes which surfaces of the frame about to be drawn on `output` are
    /// a secret window's ([`secret_owner`]): those drawn live, and the
    /// closing or resizing pictures of surfaces that were one's. Whether the
    /// whole frame is to be a plate in captures: a secret window drawn
    /// outside its place by an animation that is not its own shader (the
    /// plates follow the surfaces' places), or the lock's fading picture
    /// while a secret window is about.
    pub fn note_secret(
        &mut self,
        output: &str,
        scene: &Scene,
        surfaces: &[crate::scene::SceneSurface],
        effects: &[crate::render::effects::FrameEffect],
        veil: &[crate::render::effects::FrozenDraw],
    ) -> bool {
        use crate::render::effects::EffectKind;
        let known = |id: &ObjectId| self.secret_surfaces.values().any(|set| set.contains(id));
        let mut now: HashSet<ObjectId> = surfaces
            .iter()
            .filter(|s| secret_owner(scene, s.owner))
            .map(|s| smithay::reexports::wayland_server::Resource::id(&s.surface))
            .collect();
        for frozen in effects
            .iter()
            .flat_map(|e| e.frozen.iter().chain(e.prev.iter()))
        {
            if known(&frozen.surface.id) {
                now.insert(frozen.surface.id.clone());
            }
        }
        let moved = effects.iter().any(|e| {
            !matches!(e.kind, EffectKind::Window | EffectKind::Post)
                && surfaces
                    .get(e.live.clone())
                    .is_some_and(|live| live.iter().any(|s| secret_owner(scene, s.owner)))
        });
        let veiled = !veil.is_empty()
            && (!now.is_empty() || self.secret_surfaces.values().any(|s| !s.is_empty()));
        if now.is_empty() {
            self.secret_surfaces.remove(output);
        } else {
            self.secret_surfaces.insert(output.to_owned(), now);
        }
        moved || veiled
    }

    /// The plates of a capture of `output`'s last frame, in its working
    /// image's pixels: where the secret windows' surfaces were drawn, and
    /// glass that read them; all of the frame when `whole` or when what it
    /// drew is not known (a reset) while a secret window is about.
    fn output_plates(&self, output: &str, state: &OutputRenderState, whole: bool) -> Vec<[f32; 4]> {
        let secret = self.secret_surfaces.get(output);
        if !self.hide_secret || (secret.is_none() && !whole) {
            return Vec::new();
        }
        let Some((source, description)) = state.sample_source() else {
            return Vec::new();
        };
        let frame = [
            source.offset.0 as f32,
            source.offset.1 as f32,
            (source.offset.0 + source.size.0) as f32,
            (source.offset.1 + source.size.1) as f32,
        ];
        match (description, secret) {
            (Some(d), Some(set)) if !whole => {
                crate::protocol::screen_colour::blank_rects(d, |id| set.contains(id))
            }
            _ => vec![frame],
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

    /// How many live sessions share window `id` on its own: those that
    /// asked for a frame after their first (a screen cast or a recording,
    /// whether or not the window changed since; a single screenshot never
    /// counts). Told to the window manager as `limen_window_v1.cast`
    /// (capability `capture_marks`).
    pub fn casts(&self, id: NodeId) -> u32 {
        self.sessions
            .values()
            .filter(|s| {
                !s.stopped
                    && s.cursor.is_none()
                    && s.asked >= 2
                    && matches!(s.source, SourceKind::Toplevel(n) if n == id)
            })
            .count() as u32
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

    /// Whether a frame waits to be served.
    pub(crate) fn is_waiting(&self) -> bool {
        self.any_waiting()
    }

    /// Whether pointer motion must make frames for captures: one waits
    /// for a frame (it paints the cursor itself, from its own frame), or a
    /// cursor session follows the pointer. With the cursor on a plane,
    /// motion makes none otherwise (`crate::cursor_plane`).
    pub(crate) fn wants_pointer_frames(&self) -> bool {
        self.any_waiting() || !self.cursor_sessions.is_empty()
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
    /// Which part of the layout the output's frame shows.
    pub view: crate::render::frame::FrameView,
    /// The screen's cursor on this output (global logical coordinates),
    /// whether the screen draws it or not: what captures that paint the
    /// cursor lay over the frame.
    pub cursor: Option<crate::cursor::CursorDraw>,
    /// The cursor over each of `windows` it is over, in that window's own
    /// logical coordinates, at the window's capture scale.
    pub window_cursors: &'a [(NodeId, crate::cursor::CursorDraw)],
    /// The whole frame is a plate in captures ([`CaptureState::note_secret`]).
    pub secret_whole: bool,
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
            serve_cursor_frame(capture, frame_id, session_id);
            continue;
        }
        match session.source.clone() {
            SourceKind::Output(output) if output.name() == name => {
                let Some(last) = output_state.last_frame() else {
                    continue;
                };
                let cursor = info
                    .cursor
                    .as_ref()
                    .filter(|_| session.paint_cursors)
                    .map(|c| painted(c, &info.view, last.size));
                let delivered = Delivered {
                    serial,
                    cursor: cursor.as_ref().map(|c| c.delivered),
                };
                if session.last.is_some_and(|l| l == delivered) {
                    continue;
                }
                // What changed since the session's last frame: the output's
                // damage, and the painted cursor where it was and is.
                let mut damage =
                    capture.output_damage(&name, session.last.map(|l| l.serial), serial, last.size);
                if let Some(l) = session.last
                    && l.cursor != delivered.cursor
                {
                    for c in [l.cursor, delivered.cursor].into_iter().flatten() {
                        damage.add(cursor_rect(c));
                    }
                }
                let damage = rects_of(&damage.clipped(&Rect::of_size(last.size)));
                let meta = FrameMeta {
                    transform: output.current_transform(),
                    time: info.time,
                    damage,
                };
                let plates = capture.output_plates(&name, output_state, info.secret_whole);
                start_ext_frame(
                    capture,
                    renderer,
                    frame_id,
                    last,
                    cursor.map(|c| c.draw),
                    &plates,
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
                // surfaces at all over the locked background. A secret
                // window's is a plate, the same way.
                let locked = info.policy == CapturePolicy::LockSurfacesOnly;
                let plate =
                    capture.hide_secret && secret_owner(scene, crate::scene::Owner::Window(node));
                let surfaces = if locked || plate {
                    Vec::new()
                } else {
                    surfaces
                };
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
                let state = session.window.get_or_insert_with(|| {
                    OutputRenderState::owned_by(format!("window capture {session_id:?}"))
                });
                let outcome = render_working(
                    renderer,
                    state,
                    size,
                    scale,
                    if locked {
                        LOCKED_BLACK
                    } else if plate {
                        PLATE
                    } else {
                        info.background
                    },
                    &surfaces,
                );
                if outcome == FrameOutcome::Failed {
                    // Not drawn: the window's image is not to be copied.
                    continue;
                }
                let cursor = info
                    .window_cursors
                    .iter()
                    .find(|(n, _)| *n == node)
                    .filter(|_| session.paint_cursors && !locked && !plate)
                    .map(|(_, c)| painted(c, &crate::render::frame::FrameView::plain(scale), size));
                let delivered = Delivered {
                    serial: 0,
                    cursor: cursor.as_ref().map(|c| c.delivered),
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
                                damage.add(cursor_rect(c));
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
                    cursor.map(|c| c.draw),
                    &[],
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

    screencopy::serve(capture, renderer, output_state, &info, serial);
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
    match capture.gpu.target(
        &renderer.gpu,
        &renderer.memory,
        &buffer,
        size,
        dmabuf_allowed,
    ) {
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
    plates: &[[f32; 4]],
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
        plates,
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

/// The picture cursor sessions of a source of `scale` show (see
/// [`CaptureState::pictures`]).
fn picture_for(capture: &CaptureState, scale: f64) -> Option<&cursor::Picture> {
    capture
        .pictures
        .iter()
        .find(|(s, _)| *s == scale.to_bits())
        .and_then(|(_, p)| p.as_ref())
}

/// A cursor session's image: the screen's cursor, written on the CPU at
/// once, when it changed since the session's last frame.
fn serve_cursor_frame(capture: &mut CaptureState, frame_id: u64, session_id: u64) {
    let session = &capture.sessions[&session_id];
    let scale = session_scale(session);
    let Some(picture) = picture_for(capture, scale).cloned() else {
        // Hidden: no image until it shows again.
        return;
    };
    let shown = (picture.key, [0; 4]);
    if session.last.is_some_and(|l| l.cursor == Some(shown)) {
        // The image has not changed since.
        return;
    }
    let size = picture.size;
    if session.sent.map(|c| c.size) != Some(size) {
        // Another shape or size: new constraints, and this frame's
        // buffer no longer fits.
        let session = capture.sessions.get_mut(&session_id).unwrap();
        copy::send_constraints(session, size, false, &capture.gpu);
        fail_frame(
            capture,
            frame_id,
            ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
        );
        return;
    }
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
    match gpu::write_shm_pixels(&buffer, size, &picture.pixels) {
        JobResult::Ready => {
            capture.sessions.get_mut(&session_id).unwrap().last = Some(Delivered {
                serial: 0,
                cursor: Some(shown),
            });
            let frame = capture.frames.get_mut(&frame_id).unwrap();
            frame.state = FrameState::Done;
            copy::send_ready(
                &frame.resource,
                FrameMeta {
                    transform: Transform::Normal,
                    time: now_monotonic(),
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

/// The pointer in a captured window's own logical coordinates (its
/// geometry's corner at 0, 0), if the window is shown and the pointer is
/// over it.
pub(crate) fn window_cursor_local(
    scene: &Scene,
    node: NodeId,
    pointer: [f64; 2],
) -> Option<[f64; 2]> {
    let local = window_local(scene, node, pointer)?;
    let size = scene.node(node)?.committed_size();
    let inside = local[0] >= 0.0
        && local[1] >= 0.0
        && local[0] < f64::from(size.w)
        && local[1] < f64::from(size.h);
    inside.then_some(local)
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
    let (position, size) = scene.drawn_box(&node.props, content);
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

    /// The captures of whole outputs and of single windows the person is
    /// to be shown, `[outputs, windows]`: one per client and source,
    /// whatever protocol and buffer (shared memory or dmabuf), each from
    /// the moment it is asked for (a session made, a wlr-screencopy frame
    /// asked for) until [`CaptureState::shown_after`] after it was last
    /// seen live. A client that disconnects has ended its captures.
    pub fn capture_shared(&self) -> [u32; 2] {
        let mut all = self.capture.shared_live();
        let now = Instant::now();
        all.extend(
            self.capture
                .shared_seen
                .iter()
                .filter(|(_, at)| now.duration_since(**at) < self.capture.shown_after)
                .map(|(k, _)| k.clone()),
        );
        let outputs = all
            .iter()
            .filter(|(_, of)| matches!(of, Shared::Output(_)))
            .count();
        [outputs as u32, (all.len() - outputs) as u32]
    }

    /// Notes the captures live now as seen, forgets those that stopped
    /// counting, and wakes the loop when the next one stops (the window
    /// manager is then told).
    fn capture_note_shared(&mut self) {
        let now = Instant::now();
        let live = self.capture.shared_live();
        for key in &live {
            self.capture.shared_seen.insert(key.clone(), now);
        }
        let after = self.capture.shown_after;
        self.capture
            .shared_seen
            .retain(|_, at| now.duration_since(*at) < after);
        // When the first of those that ended stops counting.
        let next = self
            .capture
            .shared_seen
            .iter()
            .filter(|(key, _)| !live.contains(*key))
            .map(|(_, at)| *at + after)
            .min();
        if next == self.capture.shared_timer.as_ref().map(|(_, at)| *at) {
            return;
        }
        if let Some((token, _)) = self.capture.shared_timer.take() {
            self.loop_handle.remove(token);
        }
        let Some(next) = next else {
            return;
        };
        let token = self
            .loop_handle
            .insert_source(Timer::from_deadline(next), |_, _, state| {
                crate::wakes::woke("capture-shared");
                state.capture.shared_timer = None;
                // The loop's after-dispatch tells the window manager, and
                // arms the next one.
                TimeoutAction::Drop
            });
        match token {
            Ok(token) => self.capture.shared_timer = Some((token, next)),
            Err(err) => tracing::error!("cannot insert the capture count timer: {err}"),
        }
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
        let [shared_outputs, shared_windows] = self.capture_shared();
        serde_json::json!({
            "shared": { "outputs": shared_outputs, "windows": shared_windows },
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
        self.capture_note_shared();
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
                    .and_then(|n| {
                        self.scene
                            .output_for_rect(crate::state::node_rect(&self.scene, n))
                    })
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
            .map(|n| {
                self.scene
                    .outputs_for_rect(crate::state::node_rect(&self.scene, n))
            })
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
    /// left, and its waiting wlr-screencopy frames fail. Nothing kept here
    /// for it stays (its frame serial and damage history; the sessions,
    /// which live until their clients destroy them, no longer refer to it).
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
            if let Some(session) = self.capture.sessions.get_mut(&id) {
                session.source = SourceKind::Gone;
            }
        }
        for cursor in self.capture.cursor_sessions.values_mut() {
            if matches!(&cursor.source, SourceKind::Output(o) if o == output) {
                copy::update_cursor_session(cursor, None, (0.0, 0.0), None);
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
        self.capture.output_damage.remove(&output.name());
    }

    /// Entries kept for outputs by capture, by output name: frame serials,
    /// damage histories, sessions and wlr-screencopy frames (see
    /// `Limen::output_residue`).
    pub(crate) fn capture_output_entries(&self) -> Vec<(&'static str, String)> {
        let c = &self.capture;
        let mut out: Vec<(&'static str, String)> = Vec::new();
        out.extend(
            c.output_serial
                .keys()
                .map(|n| ("capture frame serials", n.clone())),
        );
        out.extend(
            c.output_damage
                .keys()
                .map(|n| ("capture damage histories", n.clone())),
        );
        out.extend(c.sessions.values().filter_map(|s| match &s.source {
            SourceKind::Output(o) => Some(("capture sessions", o.name())),
            _ => None,
        }));
        out.extend(c.cursor_sessions.values().filter_map(|s| match &s.source {
            SourceKind::Output(o) => Some(("capture cursor sessions", o.name())),
            _ => None,
        }));
        out.extend(
            c.wlr_frames
                .values()
                .map(|f| ("screencopy frames", f.output.name())),
        );
        out
    }

    /// Sends cursor sessions where the pointer is, and asks for a frame
    /// when a painted cursor moved under a waiting frame or a cursor
    /// session's picture changed.
    fn capture_track_pointer(&mut self) {
        let pointer = self.input.pointer;
        let mut moved = self.capture.last_pointer != Some(pointer);
        self.capture.last_pointer = Some(pointer);
        // The screen's cursor at every scale a cursor session needs.
        let mut scales: Vec<f64> = self
            .capture
            .sessions
            .values()
            .filter(|s| s.cursor.is_some())
            .map(|s| s.source.clone())
            .chain(
                self.capture
                    .cursor_sessions
                    .values()
                    .map(|c| c.source.clone()),
            )
            .map(|source| match source {
                SourceKind::Output(output) => output.current_scale().fractional_scale(),
                SourceKind::Toplevel(node) => self.window_scale(node),
                SourceKind::Gone => 1.0,
            })
            .collect();
        scales.sort_by(f64::total_cmp);
        scales.dedup();
        let pictures: Vec<(u64, Option<cursor::Picture>)> = scales
            .into_iter()
            .map(|scale| (scale.to_bits(), self.cursor_picture(scale)))
            .collect();
        let keys = |p: &[(u64, Option<cursor::Picture>)]| -> Vec<(u64, Option<u64>)> {
            p.iter()
                .map(|(s, p)| (*s, p.as_ref().map(|p| p.key)))
                .collect()
        };
        if keys(&pictures) != keys(&self.capture.pictures) {
            // A waiting cursor image frame may be due now.
            moved = true;
        }
        self.capture.pictures = pictures;
        // Positions are worked out after every dispatch while cursor
        // sessions exist (a window may move under a still pointer); events
        // go out only when something changed.
        let paused = self.capture_policy() == CapturePolicy::LockSurfacesOnly;
        let scales: HashMap<NodeId, f64> = self
            .capture
            .cursor_sessions
            .values()
            .map(|c| c.source.clone())
            .chain(self.capture.sessions.values().map(|s| s.source.clone()))
            .filter_map(|source| match source {
                SourceKind::Toplevel(node) => Some((node, self.window_scale(node))),
                _ => None,
            })
            .collect();
        let scales_by_node = scales.clone();
        for session in self.capture.sessions.values_mut() {
            if let SourceKind::Toplevel(node) = session.source
                && let Some(scale) = scales_by_node.get(&node)
            {
                session.scale = *scale;
            }
        }
        for cursor in self.capture.cursor_sessions.values_mut() {
            let scale = match &cursor.source {
                SourceKind::Output(output) => output.current_scale().fractional_scale(),
                SourceKind::Toplevel(node) => scales.get(node).copied().unwrap_or(1.0),
                SourceKind::Gone => 1.0,
            };
            let picture = self
                .capture
                .pictures
                .iter()
                .find(|(s, _)| *s == scale.to_bits())
                .and_then(|(_, p)| p.as_ref())
                .map(|p| (p.size, p.hotspot));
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
            copy::update_cursor_session(cursor, position, area, picture);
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
                    .is_some_and(|s| s.paint_cursors || s.cursor.is_some())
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
            crate::wakes::woke("capture-poll");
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

    /// Whether captures are being polled for (`wakes`).
    pub(crate) fn capture_polling(&self) -> bool {
        self.capture.poll_timer.is_some()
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
