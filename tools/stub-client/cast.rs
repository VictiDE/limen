//! `--cast window:APP_ID` or `--cast output:NAME`: the stub client as a
//! screen cast, the way a portal's screencast or a recorder shares a window
//! or a monitor (`ext-image-copy-capture-v1` on `ext-image-capture-source-v1`,
//! the window found through `ext-foreign-toplevel-list-v1`). It opens one
//! session and asks for the next frame as soon as the last one is ready,
//! until it is stopped (SIGTERM, SIGINT, `--duration`), the session is
//! stopped, or the compositor goes away.
//!
//! Lines: `cast-session W H` once the session said its size, `cast-frame N`
//! for each frame ready, `cast-failed REASON` for a frame that failed,
//! `cast-stopped` when the compositor stops the session. With `--cast-png
//! PATH` every frame is written to PATH (as a PNG, through a file beside
//! it, so a reader never sees half of one).

use std::{
    fs::File,
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::FileExt,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::{self, WlOutput},
        wl_registry::WlRegistry,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
        ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
        ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
        ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
    },
};

/// What is shared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The window whose app id this is (the first one listed).
    Window(String),
    /// The output of this name.
    Output(String),
}

impl Target {
    pub fn parse(v: &str) -> Result<Target, String> {
        match v.split_once(':') {
            Some(("window", app)) if !app.is_empty() => Ok(Target::Window(app.to_owned())),
            Some(("output", name)) if !name.is_empty() => Ok(Target::Output(name.to_owned())),
            _ => Err(format!(
                "--cast takes window:APP_ID or output:NAME, got {v:?}"
            )),
        }
    }
}

struct Toplevel {
    handle: ExtForeignToplevelHandleV1,
    app_id: String,
    done: bool,
    closed: bool,
}

#[derive(Default)]
struct State {
    toplevels: Vec<Toplevel>,
    /// Outputs and their names (wl_output version 4).
    outputs: Vec<(WlOutput, Option<String>)>,
    size: Option<(u32, u32)>,
    formats: Vec<u32>,
    session_done: bool,
    stopped: bool,
    /// The frame's outcome: Some(None) ready, Some(Some(reason)) failed.
    frame: Option<Option<u32>>,
}

/// Shares the target until stopped.
pub fn run(
    target: Target,
    png: Option<PathBuf>,
    stop: Arc<AtomicBool>,
    duration: Option<Duration>,
) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("cannot connect: {e}"))?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&conn).map_err(|e| format!("registry: {e}"))?;
    let qh = queue.handle();
    let bind_err = |name: &'static str| move |e| format!("{name}: {e}");
    let shm: WlShm = globals.bind(&qh, 1..=1, ()).map_err(bind_err("wl_shm"))?;
    let manager: ExtImageCopyCaptureManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(bind_err("ext_image_copy_capture_manager_v1"))?;
    let mut state = State::default();
    let deadline = duration.map(|d| Instant::now() + d);
    let pump = |queue: &mut wayland_client::EventQueue<State>,
                state: &mut State,
                what: &str,
                done: &dyn Fn(&State) -> bool|
     -> Result<bool, String> {
        while !done(state) {
            if stop.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(false);
            }
            queue.flush().map_err(|e| format!("{what}: {e}"))?;
            if let Some(guard) = queue.prepare_read() {
                let readable = {
                    let fd = guard.connection_fd();
                    let mut fds = [rustix::event::PollFd::new(
                        &fd,
                        rustix::event::PollFlags::IN,
                    )];
                    let timeout = rustix::event::Timespec {
                        tv_sec: 0,
                        tv_nsec: 100_000_000,
                    };
                    matches!(rustix::event::poll(&mut fds, Some(&timeout)), Ok(n) if n > 0)
                };
                if readable {
                    match guard.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(format!("{what}: the compositor went away: {e}")),
                    }
                }
            }
            queue
                .dispatch_pending(state)
                .map_err(|e| format!("{what}: {e}"))?;
        }
        Ok(true)
    };

    let source: ExtImageCaptureSourceV1 = match &target {
        Target::Window(app) => {
            let _list: ExtForeignToplevelListV1 = globals
                .bind(&qh, 1..=1, ())
                .map_err(bind_err("ext_foreign_toplevel_list_v1"))?;
            let sources: ExtForeignToplevelImageCaptureSourceManagerV1 =
                globals.bind(&qh, 1..=1, ()).map_err(bind_err(
                    "ext_foreign_toplevel_image_capture_source_manager_v1",
                ))?;
            let found = |s: &State| {
                s.toplevels
                    .iter()
                    .any(|t| t.done && !t.closed && t.app_id == *app)
            };
            if !pump(&mut queue, &mut state, "the window", &found)? {
                return Ok(());
            }
            let t = state
                .toplevels
                .iter()
                .find(|t| t.done && !t.closed && t.app_id == *app)
                .expect("found above");
            sources.create_source(&t.handle, &qh, ())
        }
        Target::Output(name) => {
            let sources: ExtOutputImageCaptureSourceManagerV1 = globals
                .bind(&qh, 1..=1, ())
                .map_err(bind_err("ext_output_image_capture_source_manager_v1"))?;
            for g in globals.contents().clone_list() {
                if g.interface == "wl_output" && g.version >= 4 {
                    let o: WlOutput = globals.registry().bind(g.name, 4, &qh, ());
                    state.outputs.push((o, None));
                }
            }
            let named = |s: &State| s.outputs.iter().all(|(_, n)| n.is_some());
            if !pump(&mut queue, &mut state, "the outputs' names", &named)? {
                return Ok(());
            }
            let output = state
                .outputs
                .iter()
                .find(|(_, n)| n.as_deref() == Some(name.as_str()))
                .map(|(o, _)| o.clone())
                .ok_or(format!("no output named {name}"))?;
            sources.create_source(&output, &qh, ())
        }
    };

    let session = manager.create_session(
        &source,
        ext_image_copy_capture_manager_v1::Options::empty(),
        &qh,
        (),
    );
    if !pump(&mut queue, &mut state, "the session", &|s: &State| {
        s.session_done || s.stopped
    })? {
        return Ok(());
    }
    let mut frames = 0u64;
    let mut buffer: Option<(WlBuffer, File, (u32, u32), WlShmPool)> = None;
    loop {
        if state.stopped {
            crate::say(format_args!("cast-stopped"));
            return Ok(());
        }
        let size = state.size.ok_or("the session said no size")?;
        if buffer.as_ref().is_none_or(|b| b.2 != size) {
            if frames == 0 {
                crate::say(format_args!("cast-session {} {}", size.0, size.1));
            }
            let xrgb = wl_shm::Format::Xrgb8888 as u32;
            if !state.formats.contains(&xrgb) {
                return Err("the session offers no XRGB8888".into());
            }
            let (stride, len) = (size.0 * 4, size.0 * 4 * size.1);
            let fd: OwnedFd =
                rustix::fs::memfd_create("stub-cast", rustix::fs::MemfdFlags::CLOEXEC)
                    .map_err(|e| format!("memfd: {e}"))?;
            let file = File::from(fd);
            file.set_len(u64::from(len)).map_err(|e| e.to_string())?;
            let pool = shm.create_pool(file.as_fd(), len as i32, &qh, ());
            let b = pool.create_buffer(
                0,
                size.0 as i32,
                size.1 as i32,
                stride as i32,
                wl_shm::Format::Xrgb8888,
                &qh,
                (),
            );
            if let Some((old, _, _, old_pool)) = buffer.take() {
                old.destroy();
                old_pool.destroy();
            }
            buffer = Some((b, file, size, pool));
        }
        let (b, file, _, _) = buffer.as_ref().expect("made above");
        state.frame = None;
        let frame = session.create_frame(&qh, ());
        frame.attach_buffer(b);
        frame.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        frame.capture();
        if !pump(&mut queue, &mut state, "a frame", &|s: &State| {
            s.frame.is_some() || s.stopped
        })? {
            frame.destroy();
            return Ok(());
        }
        frame.destroy();
        match state.frame {
            Some(None) => {
                frames += 1;
                if let Some(path) = &png {
                    write_png(file, size, path)?;
                }
                crate::say(format_args!("cast-frame {frames}"));
            }
            Some(Some(reason)) => {
                crate::say(format_args!("cast-failed {reason}"));
                // A changed size comes with the session's new constraints.
                state.session_done = false;
                if !pump(
                    &mut queue,
                    &mut state,
                    "the session's constraints",
                    &|s: &State| s.session_done || s.stopped,
                )? {
                    return Ok(());
                }
            }
            None => {}
        }
    }
}

/// The buffer's XRGB8888 pixels (B, G, R, X in memory) as an RGB PNG.
fn write_png(file: &File, size: (u32, u32), path: &Path) -> Result<(), String> {
    let mut raw = vec![0u8; (size.0 * size.1 * 4) as usize];
    file.read_exact_at(&mut raw, 0).map_err(|e| e.to_string())?;
    let rgb: Vec<u8> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[2], p[1], p[0]])
        .collect();
    let tmp = path.with_extension("png.part");
    {
        let out = File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(out), size.0, size.1);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&rgb).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(o) = state.outputs.iter_mut().find(|(o, _)| o == output)
        {
            o.1 = Some(name);
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            state.toplevels.push(Toplevel {
                handle: toplevel,
                app_id: String::new(),
                done: false,
                closed: false,
            });
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(t) = state.toplevels.iter_mut().find(|t| &t.handle == handle) else {
            return;
        };
        match event {
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => t.app_id = app_id,
            ext_foreign_toplevel_handle_v1::Event::Done => t.done = true,
            ext_foreign_toplevel_handle_v1::Event::Closed => t.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        match event {
            Event::BufferSize { width, height } => state.size = Some((width, height)),
            Event::ShmFormat { format } => {
                let format = match format {
                    WEnum::Value(f) => f as u32,
                    WEnum::Unknown(f) => f,
                };
                if !state.formats.contains(&format) {
                    state.formats.push(format);
                }
            }
            Event::Done => state.session_done = true,
            Event::Stopped => state.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        match event {
            Event::Ready => state.frame = Some(None),
            Event::Failed { reason } => {
                state.frame = Some(Some(match reason {
                    WEnum::Value(r) => r as u32,
                    WEnum::Unknown(r) => r,
                }))
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ExtImageCopyCaptureManagerV1);
delegate_noop!(State: ExtImageCaptureSourceV1);
delegate_noop!(State: ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);

#[cfg(test)]
mod tests {
    use super::Target;

    #[test]
    fn a_cast_names_a_window_or_an_output() {
        assert_eq!(
            Target::parse("window:mine"),
            Ok(Target::Window("mine".into()))
        );
        assert_eq!(
            Target::parse("output:HEADLESS-1"),
            Ok(Target::Output("HEADLESS-1".into()))
        );
        for bad in ["window:", "mine", "screen:x", ""] {
            assert!(Target::parse(bad).is_err(), "{bad}");
        }
    }
}
