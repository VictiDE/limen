//! `wlr-screencopy-unstable-v1`, version 3, on the same core as
//! `ext-image-copy-capture-v1`.
//!
//! A frame advertises one shm format (`XRGB8888`) and, for whole-output
//! frames where the GPU can write captures into dmabufs, `XRGB8888` as a
//! dmabuf; region frames are shm only (the region is cut out of the staging
//! image, which a dmabuf written in place has not got). `copy` takes the
//! next output frame, `copy_with_damage` the next one that differs from
//! what this client copied last with it (its first one at once). A buffer that does not fit the frame is
//! the protocol's `invalid_buffer` error, as in wlroots.

use smithay::{
    backend::allocator::Fourcc,
    output::Output,
    reexports::{
        wayland_protocols_wlr::screencopy::v1::server::{
            zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
            zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId,
            protocol::{wl_output::WlOutput, wl_shm},
        },
    },
};

use super::{
    CaptureState, FrameInfo, FrameMeta, FrameState, JobTag, WlrFrame,
    gpu::{Crop, JobResult, Target, TargetError},
};
use crate::{
    Limen,
    render::{Renderer, damage::Rect, frame::OutputRenderState},
};

pub fn create_global(dh: &DisplayHandle) {
    dh.create_global::<Limen, ZwlrScreencopyManagerV1, _>(3, ());
}

impl GlobalDispatch<ZwlrScreencopyManagerV1, ()> for Limen {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    /// Not for sandboxed clients (`protocol::security`).
    fn can_view(client: smithay::reexports::wayland_server::Client, _global_data: &()) -> bool {
        crate::protocol::security::may_see(&client, "zwlr_screencopy_manager_v1")
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        _: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_screencopy_manager_v1::Request;
        let (frame, overlay_cursor, output, region) = match request {
            Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => (frame, overlay_cursor, output, None),
            Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => (frame, overlay_cursor, output, Some([x, y, width, height])),
            Request::Destroy => return,
            _ => return,
        };
        let id = state.capture.take_id();
        let resource = data_init.init(frame, id);
        // A client's frames not copied yet are held until it destroys
        // them: a limited number (`protocol::limits`).
        let held = state
            .capture
            .wlr_frames
            .values()
            .filter(|f| f.client.as_ref() == Some(&client.id()))
            .count();
        if held >= crate::protocol::limits::MAX_CAPTURE_SESSIONS {
            tracing::debug!("a client's screencopy frames beyond the limit: failed");
            resource.failed();
            return;
        }
        let Some((output, crop)) = frame_area(&output, region) else {
            resource.failed();
            return;
        };
        let full = output
            .current_mode()
            .is_some_and(|m| (crop.width, crop.height) == (m.size.w as u32, m.size.h as u32));
        resource.buffer(
            wl_shm::Format::Xrgb8888,
            crop.width,
            crop.height,
            crop.width * 4,
        );
        if resource.version() >= 3 {
            let dmabuf = full
                && state.capture.gpu.targets.as_ref().is_some_and(|t| {
                    t.support
                        .formats
                        .iter()
                        .any(|(f, m)| f.fourcc == Fourcc::Xrgb8888 && !m.is_empty())
                });
            if dmabuf {
                resource.linux_dmabuf(Fourcc::Xrgb8888 as u32, crop.width, crop.height);
            }
            resource.buffer_done();
        }
        state.capture.wlr_frames.insert(
            id,
            WlrFrame {
                resource,
                client: Some(client.id()),
                output,
                crop,
                overlay_cursor: overlay_cursor != 0,
                buffer: None,
                with_damage: false,
                state: FrameState::Building,
            },
        );
    }
}

/// The output of a frame and the part of it the frame takes, in buffer
/// pixels; `None` if the output is gone or the region misses it.
fn frame_area(output: &WlOutput, region: Option<[i32; 4]>) -> Option<(Output, Crop)> {
    let output = Output::from_resource(output)?;
    let mode = output.current_mode()?;
    let (w, h) = (mode.size.w, mode.size.h);
    let Some([x, y, rw, rh]) = region else {
        return Some((
            output,
            Crop {
                x: 0,
                y: 0,
                width: w as u32,
                height: h as u32,
            },
        ));
    };
    // The region is in the output's logical coordinates.
    let scale = output.current_scale().fractional_scale();
    let to_px = |v: i32| (f64::from(v) * scale).round() as i32;
    let (x0, y0) = (to_px(x).clamp(0, w), to_px(y).clamp(0, h));
    let (x1, y1) = (
        to_px(x.saturating_add(rw)).clamp(0, w),
        to_px(y.saturating_add(rh)).clamp(0, h),
    );
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((
        output,
        Crop {
            x: x0 as u32,
            y: y0 as u32,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        },
    ))
}

impl Dispatch<ZwlrScreencopyFrameV1, u64> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        id: &u64,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use zwlr_screencopy_frame_v1::{Error, Request};
        let (buffer, with_damage) = match request {
            Request::Copy { buffer } => (buffer, false),
            Request::CopyWithDamage { buffer } => (buffer, true),
            Request::Destroy => return,
            _ => return,
        };
        let Some(frame) = state.capture.wlr_frames.get_mut(id) else {
            return;
        };
        if frame.state != FrameState::Building {
            resource.post_error(Error::AlreadyUsed, "the frame was already copied");
            return;
        }
        let size = (frame.crop.width, frame.crop.height);
        let full = frame
            .output
            .current_mode()
            .is_some_and(|m| size == (m.size.w as u32, m.size.h as u32));
        let checked = state.capture.gpu.target(
            &state.renderer.gpu,
            &state.renderer.memory,
            &buffer,
            size,
            full,
        );
        let frame = state.capture.wlr_frames.get_mut(id).unwrap();
        match checked {
            Ok(Target::Dmabuf(t)) if t.fourcc != Fourcc::Xrgb8888 => {
                resource.post_error(Error::InvalidBuffer, "the dmabuf is not XRGB8888");
            }
            Ok(_) => {
                frame.buffer = Some(buffer);
                frame.with_damage = with_damage;
                frame.state = FrameState::Waiting;
                state.schedule_frame();
            }
            Err(TargetError::Constraints(why)) => resource.post_error(Error::InvalidBuffer, why),
            Err(TargetError::Other(why)) => {
                tracing::debug!("screencopy frame failed: {why}");
                frame.state = FrameState::Done;
                resource.failed();
            }
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &ZwlrScreencopyFrameV1, id: &u64) {
        state.capture.wlr_frames.remove(id);
    }
}

/// Serves the waiting wlr frames of `info.output` from its new frame
/// (`serial`).
pub fn serve(
    capture: &mut CaptureState,
    renderer: &mut Renderer,
    output_state: &OutputRenderState,
    info: &FrameInfo<'_>,
    serial: u64,
) {
    let Some(last) = output_state.last_frame() else {
        return;
    };
    let name = info.output.name();
    let waiting: Vec<u64> = capture
        .wlr_frames
        .iter()
        .filter(|(_, f)| f.state == FrameState::Waiting && f.output.name() == name)
        .map(|(id, _)| *id)
        .collect();
    for id in waiting {
        let frame = &capture.wlr_frames[&id];
        let client = frame.client.clone();
        if frame.with_damage
            && let Some(client) = &client
            && capture.wlr_last.get(client).is_some_and(|s| *s >= serial)
        {
            continue;
        }
        let Some(buffer) = frame.buffer.clone() else {
            continue;
        };
        let crop = frame.crop;
        let frame_with_damage = frame.with_damage;
        let size = (crop.width, crop.height);
        let full = size == last.size;
        let cursor = info
            .cursor
            .as_ref()
            .filter(|_| frame.overlay_cursor)
            .map(|c| super::painted(c, &info.view, last.size).draw);
        // With damage: what changed since the client's last
        // `copy_with_damage`, inside the region, from its corner.
        let damage = if frame_with_damage {
            let since = client
                .as_ref()
                .and_then(|c| capture.wlr_last.get(c).copied());
            let region = capture.output_damage(&name, since, serial, last.size);
            let crop_rect = Rect::new(
                crop.x as i32,
                crop.y as i32,
                (crop.x + crop.width) as i32,
                (crop.y + crop.height) as i32,
            );
            region
                .clipped(&crop_rect)
                .rects()
                .iter()
                .map(|r| {
                    [
                        r.x0 - crop_rect.x0,
                        r.y0 - crop_rect.y0,
                        r.width() as i32,
                        r.height() as i32,
                    ]
                })
                .collect()
        } else {
            Vec::new()
        };
        let meta = FrameMeta {
            transform: info.output.current_transform(),
            time: info.time,
            damage,
        };
        let target = match capture
            .gpu
            .target(&renderer.gpu, &renderer.memory, &buffer, size, full)
        {
            Ok(target) => target,
            Err(err) => {
                tracing::debug!("screencopy frame failed: {err}");
                let frame = capture.wlr_frames.get_mut(&id).unwrap();
                frame.state = FrameState::Done;
                frame.resource.failed();
                continue;
            }
        };
        let crop = matches!(target, Target::Shm(_)).then_some(crop);
        let plates = capture.output_plates(&name, output_state, info.secret_whole);
        capture.gpu.submit(
            renderer,
            last,
            target,
            crop,
            cursor,
            &plates,
            JobTag::Wlr { frame: id, meta },
        );
        capture.wlr_frames.get_mut(&id).unwrap().state = FrameState::InFlight;
        if let Some(client) = client {
            // Only `copy_with_damage` keeps a history: a client's first one
            // comes at once, as in wlroots.
            if frame_with_damage {
                capture.wlr_last.insert(client.clone(), serial);
            }
            capture
                .wlr_active
                .insert(client, (name.clone(), std::time::Instant::now()));
        }
    }
}

/// Fails a wlr frame whose capture was cancelled (the session locked).
pub fn cancel_frame(capture: &mut CaptureState, id: u64) {
    if let Some(frame) = capture.wlr_frames.get_mut(&id)
        && frame.state == FrameState::InFlight
    {
        frame.state = FrameState::Done;
        if frame.resource.is_alive() {
            frame.resource.failed();
        }
    }
}

/// The GPU finished (or gave up on) wlr frame `id`.
pub fn finish_frame(capture: &mut CaptureState, id: u64, meta: FrameMeta, result: JobResult) {
    let Some(frame) = capture.wlr_frames.get_mut(&id) else {
        return;
    };
    if frame.state != FrameState::InFlight || !frame.resource.is_alive() {
        return;
    }
    frame.state = FrameState::Done;
    match result {
        JobResult::Ready => {
            frame
                .resource
                .flags(zwlr_screencopy_frame_v1::Flags::empty());
            if frame.with_damage {
                for [x, y, w, h] in &meta.damage {
                    frame
                        .resource
                        .damage(*x as u32, *y as u32, *w as u32, *h as u32);
                }
            }
            let secs = meta.time.as_secs();
            frame
                .resource
                .ready((secs >> 32) as u32, secs as u32, meta.time.subsec_nanos());
        }
        JobResult::Failed(why) => {
            tracing::debug!(id, "screencopy frame failed: {why}");
            frame.resource.failed();
            if let Some(client) = &frame.client {
                capture.wlr_last.remove(client);
            }
        }
    }
}
