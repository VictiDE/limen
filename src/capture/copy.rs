//! `ext-image-copy-capture-v1`: sessions, frames and cursor sessions.
//!
//! A session advertises its constraints when it is made and again when they
//! change (a window resized): the buffer size, the shm formats
//! (`XRGB8888`, `ARGB8888`) and, where the GPU can write captures into
//! dmabufs, the render node and every format with the modifiers it can draw
//! into. A frame's `capture` asks for the next frame that is due (see the
//! module documentation of `crate::capture`), served when the output next
//! makes a frame; a buffer that does not fit fails with
//! `buffer_constraints`. A session whose source goes away sends `stopped`.
//!
//! A cursor session reports where the pointer's hotspot is relative to the
//! source (`enter`, `position`, `hotspot`, `leave`) and has an image session
//! of its own whose frames are the cursor image (shm `ARGB8888` only; the
//! image changes never, so after the first frame no other is due).

use smithay::reexports::{
    wayland_protocols::ext::image_copy_capture::v1::server::{
        ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
        ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
        ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
        ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
    },
    wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        backend::ClientId,
        protocol::{wl_output, wl_shm},
    },
};

use super::{
    CaptureState, Constraints, CursorSession, Frame, FrameMeta, FrameState, Session, SourceKind,
    cursor,
    gpu::{CaptureGpu, JobResult, SHM_FORMATS},
};
use crate::{Limen, scene::NodeId};

pub fn create_global(dh: &DisplayHandle) {
    dh.create_global::<Limen, ExtImageCopyCaptureManagerV1, _>(1, ());
}

impl GlobalDispatch<ExtImageCopyCaptureManagerV1, ()> for Limen {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ExtImageCopyCaptureManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    /// Not for sandboxed clients (`protocol::security`).
    fn can_view(client: smithay::reexports::wayland_server::Client, _global_data: &()) -> bool {
        crate::protocol::security::may_see(&client, "ext_image_copy_capture_manager_v1")
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        manager: &ExtImageCopyCaptureManagerV1,
        request: ext_image_copy_capture_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use ext_image_copy_capture_manager_v1::{Error, Options, Request};
        match request {
            Request::CreateSession {
                session,
                source,
                options,
            } => {
                let paint_cursors = match options {
                    WEnum::Value(options) => options.contains(Options::PaintCursors),
                    WEnum::Unknown(bits) => {
                        manager.post_error(Error::InvalidOption, format!("options {bits:#x}"));
                        return;
                    }
                };
                let source = source
                    .data::<SourceKind>()
                    .cloned()
                    .unwrap_or(SourceKind::Gone);
                let id = state.capture.take_id();
                let resource = data_init.init(session, id);
                let mut session = Session {
                    resource,
                    client: Some(client.id()),
                    source,
                    cursor: None,
                    paint_cursors,
                    sent: None,
                    frame: None,
                    last: None,
                    stopped: false,
                    window: None,
                    window_damage: Default::default(),
                    scale: 1.0,
                    asked: 0,
                };
                // Each session may hold a working image on the GPU: a client
                // has a limited number (`protocol::limits`); beyond, a new
                // one is stopped at once.
                let live = state
                    .capture
                    .sessions
                    .values()
                    .filter(|s| {
                        !s.stopped && s.resource.client().is_some_and(|c| c.id() == client.id())
                    })
                    .count();
                let over = live >= crate::protocol::limits::MAX_CAPTURE_SESSIONS;
                if over {
                    tracing::debug!("a client's capture sessions beyond the limit: stopped");
                }
                match state.capture_source_size(&session.source).filter(|_| !over) {
                    Some(size) => {
                        let dmabuf = state.capture.dmabuf_targets();
                        send_constraints(&mut session, size, dmabuf, &state.capture.gpu);
                    }
                    None => {
                        session.stopped = true;
                        session.resource.stopped();
                    }
                }
                tracing::debug!(id, source = ?session.source, paint_cursors, "capture session");
                state.capture.sessions.insert(id, session);
            }
            Request::CreatePointerCursorSession {
                session,
                source,
                pointer: _,
            } => {
                let source = source
                    .data::<SourceKind>()
                    .cloned()
                    .unwrap_or(SourceKind::Gone);
                let id = state.capture.take_id();
                let resource = data_init.init(session, id);
                state.capture.cursor_sessions.insert(
                    id,
                    CursorSession {
                        resource,
                        source,
                        session: None,
                        inside: false,
                        position: None,
                        hotspot: None,
                    },
                );
                // Tell it where the pointer is after this dispatch.
                state.capture.last_pointer = None;
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl Limen {
    /// The buffer size of a source now; `None` if it is gone.
    fn capture_source_size(&self, source: &SourceKind) -> Option<(u32, u32)> {
        match source {
            SourceKind::Output(output) => {
                let mode = output.current_mode()?;
                Some((mode.size.w.max(1) as u32, mode.size.h.max(1) as u32))
            }
            SourceKind::Toplevel(node) => {
                let (_, logical) = self.scene.window_alone(*node)?;
                Some(super::buffer_size(logical, self.window_scale(*node)))
            }
            SourceKind::Gone => None,
        }
    }
}

/// Sends a session its constraints (and records them).
pub fn send_constraints<T>(
    session: &mut Session,
    size: (u32, u32),
    dmabuf: bool,
    gpu: &CaptureGpu<T>,
) {
    let resource = &session.resource;
    resource.buffer_size(size.0, size.1);
    let cursor_image = session.cursor.is_some();
    if cursor_image {
        resource.shm_format(wl_shm::Format::Argb8888);
    } else {
        for format in SHM_FORMATS {
            resource.shm_format(*format);
        }
    }
    let dmabuf = dmabuf && !cursor_image;
    if let Some(targets) = gpu.targets.as_ref().filter(|_| dmabuf) {
        resource.dmabuf_device(targets.support.device.to_ne_bytes().to_vec());
        for (format, modifiers) in &targets.support.formats {
            let fits: Vec<u8> = modifiers
                .iter()
                .filter(|m| m.max_extent.0 >= size.0 && m.max_extent.1 >= size.1)
                .flat_map(|m| m.modifier.to_ne_bytes())
                .collect();
            if !fits.is_empty() {
                resource.dmabuf_format(format.fourcc as u32, fits);
            }
        }
    }
    resource.done();
    session.sent = Some(Constraints { size, dmabuf });
}

impl Dispatch<ExtImageCopyCaptureSessionV1, u64> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ExtImageCopyCaptureSessionV1,
        request: ext_image_copy_capture_session_v1::Request,
        id: &u64,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use ext_image_copy_capture_session_v1::{Error, Request};
        match request {
            Request::CreateFrame { frame } => {
                let has_frame = state
                    .capture
                    .sessions
                    .get(id)
                    .is_some_and(|s| s.frame.is_some());
                if has_frame {
                    resource.post_error(Error::DuplicateFrame, "the previous frame still exists");
                    return;
                }
                let frame_id = state.capture.take_id();
                let frame = data_init.init(frame, frame_id);
                state.capture.frames.insert(
                    frame_id,
                    Frame {
                        resource: frame,
                        session: *id,
                        buffer: None,
                        state: FrameState::Building,
                    },
                );
                if let Some(session) = state.capture.sessions.get_mut(id) {
                    session.frame = Some(frame_id);
                }
            }
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &ExtImageCopyCaptureSessionV1, id: &u64) {
        if let Some(session) = state.capture.sessions.remove(id)
            && let Some(cursor) = session.cursor
            && let Some(cursor) = state.capture.cursor_sessions.get_mut(&cursor)
        {
            cursor.session = None;
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, u64> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ExtImageCopyCaptureFrameV1,
        request: ext_image_copy_capture_frame_v1::Request,
        id: &u64,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use ext_image_copy_capture_frame_v1::{Error, FailureReason, Request};
        let Some(frame) = state.capture.frames.get_mut(id) else {
            return;
        };
        let building = frame.state == FrameState::Building;
        match request {
            Request::AttachBuffer { buffer } => {
                if !building {
                    resource.post_error(Error::AlreadyCaptured, "attach after capture");
                    return;
                }
                frame.buffer = Some(buffer);
            }
            Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                if !building {
                    resource.post_error(Error::AlreadyCaptured, "damage after capture");
                    return;
                }
                if x < 0 || y < 0 || width <= 0 || height <= 0 {
                    resource.post_error(
                        Error::InvalidBufferDamage,
                        format!("damage {x},{y} {width}x{height}"),
                    );
                }
                // Every capture redraws the whole buffer: the damage the
                // client tracks is always covered.
            }
            Request::Capture => {
                if !building {
                    resource.post_error(Error::AlreadyCaptured, "capture sent twice");
                    return;
                }
                if frame.buffer.is_none() {
                    resource.post_error(Error::NoBuffer, "capture without a buffer");
                    return;
                }
                let stopped = state
                    .capture
                    .sessions
                    .get(&frame.session)
                    .is_none_or(|s| s.stopped);
                if stopped {
                    frame.state = FrameState::Done;
                    resource.failed(FailureReason::Stopped);
                    return;
                }
                frame.state = FrameState::Waiting;
                if let Some(session) = state.capture.sessions.get_mut(&frame.session) {
                    session.asked = session.asked.saturating_add(1).min(2);
                }
                state.schedule_frame();
            }
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &ExtImageCopyCaptureFrameV1, id: &u64) {
        if let Some(frame) = state.capture.frames.remove(id)
            && let Some(session) = state.capture.sessions.get_mut(&frame.session)
            && session.frame == Some(*id)
        {
            session.frame = None;
        }
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, u64> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &ExtImageCopyCaptureCursorSessionV1,
        request: ext_image_copy_capture_cursor_session_v1::Request,
        id: &u64,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::{Error, Request};
        match request {
            Request::GetCaptureSession { session } => {
                let Some(cursor) = state.capture.cursor_sessions.get(id) else {
                    return;
                };
                if cursor.session.is_some() {
                    resource.post_error(Error::DuplicateSession, "get_capture_session sent twice");
                    return;
                }
                let source = cursor.source.clone();
                let session_id = state.capture.take_id();
                let resource = data_init.init(session, session_id);
                let mut session = Session {
                    resource,
                    client: Some(client.id()),
                    source,
                    cursor: Some(*id),
                    paint_cursors: false,
                    sent: None,
                    frame: None,
                    last: None,
                    stopped: false,
                    window: None,
                    window_damage: Default::default(),
                    scale: 1.0,
                    asked: 0,
                };
                if matches!(session.source, SourceKind::Gone) {
                    session.stopped = true;
                    session.resource.stopped();
                } else {
                    let scale = match &session.source {
                        SourceKind::Output(output) => output.current_scale().fractional_scale(),
                        SourceKind::Toplevel(node) => state.window_scale(*node),
                        SourceKind::Gone => 1.0,
                    };
                    session.scale = scale;
                    // The screen's cursor now (the default arrow's size
                    // while it is hidden); a new picture sends new
                    // constraints with the next frame.
                    let size = state
                        .cursor_picture(scale)
                        .or_else(|| {
                            let renderer = &state.renderer;
                            let (image, factor) = state.clients.cursor.named_image(
                                renderer,
                                smithay::input::pointer::CursorIcon::Default,
                                scale,
                            );
                            Some(cursor::Picture {
                                key: 0,
                                size: (
                                    ((f64::from(image.width) * factor * scale).round() as u32)
                                        .max(1),
                                    ((f64::from(image.height) * factor * scale).round() as u32)
                                        .max(1),
                                ),
                                hotspot: (0, 0),
                                pixels: Vec::new(),
                            })
                        })
                        .map_or((1, 1), |p| p.size);
                    send_constraints(&mut session, size, false, &state.capture.gpu);
                }
                state.capture.sessions.insert(session_id, session);
                if let Some(cursor) = state.capture.cursor_sessions.get_mut(id) {
                    cursor.session = Some(session_id);
                }
            }
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &ExtImageCopyCaptureCursorSessionV1, id: &u64) {
        if let Some(cursor) = state.capture.cursor_sessions.remove(id)
            && let Some(session) = cursor.session
            && let Some(session) = state.capture.sessions.get_mut(&session)
        {
            session.cursor = None;
            session.stopped = true;
            session.resource.stopped();
        }
    }
}

/// Stops a session: `stopped`, and its waiting frame fails.
pub fn stop_session(capture: &mut CaptureState, id: u64) {
    let Some(session) = capture.sessions.get_mut(&id) else {
        return;
    };
    if session.stopped {
        return;
    }
    session.stopped = true;
    session.window = None;
    session.resource.stopped();
    tracing::debug!(id, "capture session stopped");
    if let Some(frame) = session.frame
        && let Some(frame) = capture.frames.get_mut(&frame)
        && matches!(frame.state, FrameState::Waiting | FrameState::Building)
    {
        frame.state = FrameState::Done;
        frame
            .resource
            .failed(ext_image_copy_capture_frame_v1::FailureReason::Stopped);
    }
}

/// Window `node` went away: its sessions stop, its cursor sessions are
/// told the cursor left.
pub fn source_gone(capture: &mut CaptureState, node: NodeId) {
    let ids: Vec<u64> = capture
        .sessions
        .iter()
        .filter(|(_, s)| matches!(s.source, SourceKind::Toplevel(n) if n == node))
        .map(|(id, _)| *id)
        .collect();
    for id in ids {
        if let Some(session) = capture.sessions.get_mut(&id) {
            session.source = SourceKind::Gone;
        }
        stop_session(capture, id);
    }
    for cursor in capture.cursor_sessions.values_mut() {
        if matches!(cursor.source, SourceKind::Toplevel(n) if n == node) {
            if cursor.inside {
                cursor.resource.leave();
                cursor.inside = false;
            }
            cursor.source = SourceKind::Gone;
        }
    }
}

/// Tells a cursor session where the hotspot is (`position`, in the
/// source's buffer pixels, `None` when the source does not show the
/// pointer) given the source's size `area` and the cursor picture's size
/// and hotspot (`None` while the cursor is hidden).
pub fn update_cursor_session(
    cursor: &mut CursorSession,
    position: Option<[f64; 2]>,
    area: (f64, f64),
    picture: Option<((u32, u32), (i32, i32))>,
) {
    let position = position.map(|p| [p[0].floor() as i32, p[1].floor() as i32]);
    let inside = match (position, picture) {
        (Some(p), Some((image, hotspot))) => {
            let x = f64::from(p[0] - hotspot.0);
            let y = f64::from(p[1] - hotspot.1);
            x < area.0 && y < area.1 && x + f64::from(image.0) > 0.0 && y + f64::from(image.1) > 0.0
        }
        _ => false,
    };
    let hotspot = picture.map(|(_, h)| h).unwrap_or_default();
    if !inside {
        if cursor.inside {
            cursor.resource.leave();
            cursor.inside = false;
            cursor.position = None;
        }
        return;
    }
    let position = position.unwrap();
    if !cursor.inside {
        cursor.resource.enter();
        cursor.inside = true;
        cursor.resource.position(position[0], position[1]);
        cursor.resource.hotspot(hotspot.0, hotspot.1);
        cursor.position = Some(position);
        cursor.hotspot = Some(hotspot);
        return;
    }
    if cursor.hotspot != Some(hotspot) {
        cursor.resource.hotspot(hotspot.0, hotspot.1);
        cursor.hotspot = Some(hotspot);
    }
    if cursor.position != Some(position) {
        cursor.resource.position(position[0], position[1]);
        cursor.position = Some(position);
    }
}

/// Sends a finished frame's metadata and `ready`.
pub fn send_ready(frame: &ExtImageCopyCaptureFrameV1, meta: FrameMeta) {
    frame.transform(wl_output::Transform::from(meta.transform));
    for [x, y, w, h] in &meta.damage {
        frame.damage(*x, *y, *w, *h);
    }
    let secs = meta.time.as_secs();
    frame.presentation_time((secs >> 32) as u32, secs as u32, meta.time.subsec_nanos());
    frame.ready();
}

/// The GPU finished (or gave up on) frame `id`.
pub fn finish_frame(capture: &mut CaptureState, id: u64, meta: FrameMeta, result: JobResult) {
    let Some(frame) = capture.frames.get_mut(&id) else {
        // The client destroyed the frame meanwhile.
        return;
    };
    if frame.state != FrameState::InFlight || !frame.resource.is_alive() {
        return;
    }
    frame.state = FrameState::Done;
    match result {
        JobResult::Ready => send_ready(&frame.resource, meta),
        JobResult::Failed(why) => {
            tracing::debug!(id, "capture frame failed: {why}");
            frame
                .resource
                .failed(ext_image_copy_capture_frame_v1::FailureReason::Unknown);
            if let Some(session) = capture.sessions.get_mut(&frame.session) {
                session.last = None;
            }
        }
    }
}
