//! The debug socket: a private control channel for scenario tests and for
//! people looking at a running compositor.
//!
//! `limen --debug-socket NAME` listens on a Unix socket (a name inside
//! `$XDG_RUNTIME_DIR`, or an absolute path). It is off unless asked for: who
//! can connect can read the screen and type into every window, so it belongs
//! in a private runtime directory, the way tests use it.
//!
//! The protocol is one request per line and one reply per request, a single
//! line of JSON: `{"ok":true,...}` or `{"ok":false,"error":"..."}`.
//!
//! | Request | Reply / effect |
//! |---|---|
//! | `state` | the scene: the outputs (name, area, scale, transform, mode, usable area, identity; `output` is the primary one), windows (with their own popups, their decorations and the decorations' popups), shell surfaces, views, layers (with their output), focus, window manager, motion, live captures per output and window, the gamma controls, the session lock (see [`state`]) |
//! | `screenshot PATH [OUTPUT]` | writes the last rendered frame of the primary output (or of the output named OUTPUT) as PNG, in its mode's orientation |
//! | `screenshot-displayed PATH [OUTPUT]` | as `screenshot`, through the output's gamma ramp (night light, `zwlr_gamma_control_v1`): what the monitor shows. Screenshots and captures leave the ramp out, as the display engine applies it after scan-out |
//! | `screenshot-layout PATH [SCALE]` | writes the whole layout as one PNG: every output's last frame upright at its place, SCALE pixels per logical pixel (default 1) |
//! | `output-add SPEC` | headless: plugs in an output (`WIDTHxHEIGHT[@SCALE][+X+Y][:key=value]...`, as `--output`) |
//! | `output-remove NAME` | headless: unplugs the output |
//! | `output-set NAME SPEC` | headless: gives the output a new mode, scale, transform or position (its name and identity stay) |
//! | `dump DIR` | writes `DIR/state.json` and `DIR/frame.png` (the directory is created) |
//! | `key CODE press\|release` | a key event by Linux code, as from a keyboard |
//! | `pointer X Y` | moves the pointer to a global position |
//! | `button CODE press\|release` | a pointer button by Linux code (`BTN_LEFT` = 272) |
//! | `under X Y` | what a press at that global point reaches, as drawn now: `{"under": {"window": ID} \| {"decoration": ID} \| {"shell": ID} \| {"layer": ID, "namespace": NS} \| {"lock": true} \| null, "local": [X, Y]}` (the topmost surface whose input region holds it) |
//! | `motion DX DY` | moves the pointer by a delta, as a mouse does (relative motion, constraints) |
//! | `scroll DX DY` | scrolls by DX, DY logical pixels (a finger on a touchpad) |
//! | `scroll stop` | the fingers lifted (`axis_stop` on both axes, source finger: where a client's kinetic scrolling begins) |
//! | `axis vertical\|horizontal VALUE [v120 N]` | a mouse wheel: VALUE logical pixels on one axis, with N 120ths of a notch (default: 120 per 15 pixels, rounded) |
//! | `power off\|on [OUTPUT]` | powers every output (or the one named) off until the next input, or on again (`output::power`); `state`'s `power` says which are off |
//! | `switch lid closed\|open`, `switch tablet-mode on\|off` | with `LIMEN_TEST_HOOKS=1` only: the laptop lid's or a convertible's tablet-mode switch, as libinput sends it |
//! | `test-alloc-fail import\|blur\|frame\|capture N` | with `LIMEN_TEST_HOOKS=1` only: the next N allocations of that class report that the card is out of memory (`render::memory`; 0 ends it); `state`'s `gpu.memory` counts what was refused |
//! | `gpu-memory [table]` | limen's GPU memory item by item (`render::accounting`): every texture and buffer of wgpu's allocator by kind, owner, purpose, format, size and mips, the allocator's blocks (reserved, used, the largest free range), memory outside the allocator (scan-out images, clients' dmabufs), totals by kind; `table` as text |
//! | `memory [trim]` | malloc's counts (`state`'s `memory`: bytes in use, free in the arenas, mapped on their own, the arenas' total, how many arenas; `rust_live`: the bytes Rust holds, apart from the C libraries; `upload_scratch`: the shm upload buffer among them; `heap`); with `trim`, after letting go of what only makes frames cheaper (every output's glass ladder and animation layers, `OutputRenderState::trim`) and giving malloc's free pages back |
//! | `record-frames [off]` | from now on every rendered frame is read back and kept (slow; tests), up to 2 GiB of pictures not yet taken (`protocol::lock::RECORD_BUDGET`); `off` ends it and drops what was not taken |
//! | `recorded-frames DIR` | writes the kept frames as `DIR/frame-N.png` and forgets them (recording goes on until `record-frames off`); the reply lists each with `output`, `number`, `locked` and `confirmed`, and `dropped`: the frames not kept since the last time, the budget being full |
//!
//! Input goes through the same path as a real device's: bindings, the
//! input hold, focus. `limen debug NAME REQUEST...` sends one request from
//! the command line and prints the reply.
//!
//! Geometry is in global logical pixels and is what the last state of the
//! scene draws: `rect` is where a node's box is now (moving or not),
//! `target` where its position is going. `settled` is true when nothing
//! moves, every change has been rendered, the window manager is idle and
//! nothing is held back for it: a scenario waits for it before comparing
//! pictures. `motion` says whether anything moves, how many frames in a
//! row motion asked for without anything changing (`unseen_frames`, the
//! most of any output; once every output that presents has
//! `motion::unseen::UNSEEN_FRAMES` the motions end, which `ended_unseen`
//! counts; `ended_dark` counts motions ended because no output presented
//! at all) and how many frames came out unchanged in all, since limen
//! started (a total, not a run of frames): a frame is drawn
//! only for a change, and nothing stays "moving" without one. `glass` lists
//! a surface's committed material regions (`limen_materials_v1`: rect in
//! surface-local logical pixels, opacity);
//! `high_contrast` says whether they are drawn as fills. `focused` is where
//! keys go now (the seat keyboard's own focus, a popup counting for the
//! surface it belongs to); `keyboard.grabbed` and `keyboard.popup` say
//! whether a grab holds the keyboard and whether a popup has it, and
//! `keyboard.grab_consistent` that a popup grab holding the keyboard has a
//! live popup (debug builds assert it after every dispatch).

use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
};

use anyhow::Context;
use calloop::{Interest, LoopHandle, Mode as PollMode, PostAction, generic::Generic};
use serde_json::{Value, json};
use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Rectangle},
    wayland::shell::wlr_layer::{ExclusiveZone, KeyboardInteractivity, Layer},
};

use crate::{
    Limen,
    input::{FocusTarget, InputEvent},
    protocol::materials::current_regions,
    scene::{NodeId, Placement, tree::surface_size},
};

/// The listening debug socket. Removing it from disk when dropped (only
/// if it is still this socket, not whatever took its name since).
#[derive(Debug)]
pub struct DebugSocket {
    path: PathBuf,
    /// Device and inode of the socket file.
    file: (u64, u64),
}

impl Drop for DebugSocket {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.file) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether the debug socket's test hooks are on (`LIMEN_TEST_HOOKS=1` in
/// limen's environment): requests that break things on purpose, for tests
/// of limen as a process.
pub(crate) fn test_hooks() -> bool {
    std::env::var_os("LIMEN_TEST_HOOKS").is_some_and(|v| v == "1")
}

/// The longest request line; a client that sends more is disconnected.
const MAX_LINE: usize = 64 * 1024;

/// Whether `dir` is private to this user: owned by them, no access for
/// group or others (the debug socket injects input and reads the screen).
fn private_directory(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
    anyhow::ensure!(
        meta.uid() == rustix::process::getuid().as_raw() && meta.mode() & 0o077 == 0,
        "the debug socket's directory {} must be the user's own with mode 0700 \
         (it gives whoever can connect the keyboard and the screen)",
        dir.display()
    );
    Ok(())
}

/// Where a socket option points: an absolute path, or a name in
/// `$XDG_RUNTIME_DIR`.
pub fn socket_path(name: &str) -> anyhow::Result<PathBuf> {
    if name.contains('/') {
        let path = PathBuf::from(name);
        anyhow::ensure!(path.is_absolute(), "socket path {name:?} is not absolute");
        return Ok(path);
    }
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(dir).join(name))
}

/// Starts listening on the debug socket and serves it from the event loop.
pub fn listen(handle: &LoopHandle<'static, Limen>, name: &str) -> anyhow::Result<DebugSocket> {
    let path = socket_path(name)?;
    private_directory(path.parent().unwrap_or(Path::new("/")))?;
    // A socket left over by a compositor that died is in the way; one that
    // answers belongs to a live one.
    if path.exists() {
        anyhow::ensure!(
            crate::sockpath::connect(&path).is_err(),
            "the debug socket {} is in use",
            path.display()
        );
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    // However long the runtime directory (`sockpath`).
    let listener =
        crate::sockpath::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    listener.set_nonblocking(true)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    let socket = {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(&path)?;
        DebugSocket {
            path,
            file: (meta.dev(), meta.ino()),
        }
    };
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, PollMode::Level),
            |_, listener, state| {
                crate::wakes::woke("debug");
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => state.debug_client(stream),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            tracing::warn!("debug socket: {e}");
                            break;
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| anyhow::anyhow!("inserting the debug socket: {e}"))?;
    Ok(socket)
}

/// One connection: reads lines as they come, answers each.
struct Connection {
    reader: BufReader<UnixStream>,
    line: String,
}

impl Limen {
    fn debug_client(&mut self, stream: UnixStream) {
        // The user's own processes only.
        let uid = rustix::net::sockopt::socket_peercred(&stream).map(|c| c.uid);
        if uid.ok() != Some(rustix::process::getuid()) {
            tracing::warn!("debug socket: a connection of another user refused");
            return;
        }
        if let Err(e) = stream.set_nonblocking(true) {
            tracing::warn!("debug socket: {e}");
            return;
        }
        let Ok(clone) = stream.try_clone() else {
            return;
        };
        let mut connection = Connection {
            reader: BufReader::new(clone),
            line: String::new(),
        };
        let source = Generic::new(stream, Interest::READ, PollMode::Level);
        let inserted = self
            .loop_handle
            .insert_source(source, move |_, stream, state| {
                crate::wakes::woke("debug");
                loop {
                    match connection.reader.read_line(&mut connection.line) {
                        Ok(0) => return Ok(PostAction::Remove),
                        Ok(_) if connection.line.ends_with('\n') => {
                            let request = std::mem::take(&mut connection.line);
                            let reply = state.debug_request(request.trim());
                            // Replies are small; write them in one go.
                            let mut stream: &UnixStream = stream;
                            let _ = stream.set_nonblocking(false);
                            // A client that does not read stalls limen at
                            // most this long, then is dropped.
                            let _ =
                                stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
                            let written = writeln!(stream, "{reply}");
                            let _ = stream.set_nonblocking(true);
                            if written.is_err() {
                                return Ok(PostAction::Remove);
                            }
                        }
                        Ok(_) if connection.line.len() > MAX_LINE => {
                            return Ok(PostAction::Remove);
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            return Ok(PostAction::Continue);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => return Ok(PostAction::Remove),
                    }
                }
            });
        if let Err(e) = inserted {
            tracing::warn!("debug socket: cannot serve a connection: {e}");
        }
    }

    /// Answers one request line.
    pub fn debug_request(&mut self, line: &str) -> Value {
        match self.debug_run(line) {
            Ok(Value::Object(mut map)) => {
                map.insert("ok".into(), Value::Bool(true));
                Value::Object(map)
            }
            Ok(other) => json!({ "ok": true, "value": other }),
            Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
        }
    }

    fn debug_run(&mut self, line: &str) -> anyhow::Result<Value> {
        let words: Vec<&str> = line.split_whitespace().collect();
        let pressed = |word: &str| match word {
            "press" | "down" => Ok(true),
            "release" | "up" => Ok(false),
            other => Err(anyhow::anyhow!("{other:?} is neither press nor release")),
        };
        let number = |word: &str| -> anyhow::Result<f64> {
            word.parse()
                .with_context(|| format!("{word:?} is not a number"))
        };
        match words.as_slice() {
            ["state"] => Ok(self.debug_state()),
            ["screenshot", path] => {
                self.read_last_frame()?.save_png(Path::new(path))?;
                Ok(json!({ "path": path }))
            }
            ["screenshot", path, name] => {
                let output = self
                    .scene
                    .output_named(name)
                    .cloned()
                    .with_context(|| format!("no output named {name}"))?;
                self.read_output_frame(&output)?.save_png(Path::new(path))?;
                Ok(json!({ "path": path }))
            }
            // What the monitor shows: the frame through the output's gamma
            // ramp (night light), which screenshots leave out.
            ["screenshot-displayed", path, rest @ ..] => {
                let output = match rest {
                    [] => self.scene.primary_output().cloned(),
                    [name] => self.scene.output_named(name).cloned(),
                    _ => anyhow::bail!("usage: screenshot-displayed PATH [OUTPUT]"),
                }
                .context("no such output")?;
                self.read_displayed_frame(&output)?
                    .save_png(Path::new(path))?;
                Ok(json!({ "path": path }))
            }
            ["screenshot-layout", path, rest @ ..] => {
                let scale = match rest {
                    [] => 1.0,
                    [s] => number(s)?,
                    _ => anyhow::bail!("usage: screenshot-layout PATH [SCALE]"),
                };
                anyhow::ensure!(scale > 0.0 && scale <= 8.0, "the scale is out of range");
                self.read_layout_frame(scale)?.save_png(Path::new(path))?;
                Ok(json!({ "path": path }))
            }
            // Test hooks (`LIMEN_TEST_HOOKS=1` only): the GPU device is lost
            // now, or at its next submission (`docs/gpu-errors.md`).
            ["test-lose-gpu", when] if test_hooks() => {
                match *when {
                    "now" => self.renderer.gpu.lose_for_test(),
                    "submit" => self.renderer.gpu.lose_on_next_submit(),
                    other => anyhow::bail!("{other:?} is neither now nor submit"),
                }
                // A frame is submitted: every output paints in full.
                self.backend.forget_frames();
                self.mark_changed();
                Ok(json!({}))
            }
            // Test hook: the next N allocations of a class report that the
            // card is out of memory (`render::memory`); 0 ends it.
            ["test-alloc-fail", class, n] if test_hooks() => {
                let class = crate::render::memory::AllocClass::parse(class).ok_or_else(|| {
                    anyhow::anyhow!("{class:?} is not one of import, blur, frame, capture")
                })?;
                let n: u32 = n.parse().context("N")?;
                self.renderer.memory.fail_next(class, n);
                // Frames that would make it: every output paints in full.
                self.backend.forget_frames();
                self.mark_changed();
                Ok(json!({ "memory": self.renderer.memory.describe() }))
            }
            // Test hook: a privileged global withheld from the clients
            // that connect from now on (`on`), or shown to them again
            // (`off`); clients already connected keep what they saw.
            ["test-withhold-global", name, switch @ ("on" | "off")] if test_hooks() => {
                anyhow::ensure!(
                    crate::protocol::security::WITHHOLDABLE.contains(name),
                    "{name} cannot be withheld (only {})",
                    crate::protocol::security::WITHHOLDABLE.join(", ")
                );
                let mut withheld: Vec<String> = self
                    .withheld_globals
                    .iter()
                    .filter(|w| w != name)
                    .cloned()
                    .collect();
                if *switch == "on" {
                    withheld.push(name.to_string());
                }
                self.withheld_globals = std::sync::Arc::new(withheld);
                Ok(json!({ "withheld": *self.withheld_globals }))
            }
            // Test hook: a panic outside any client's requests, which ends
            // limen (status 3 while the session is locked).
            ["test-panic"] if test_hooks() => {
                panic!("test hook: a panic outside any client's requests")
            }
            ["output-add", spec] => {
                let spec = spec.parse().map_err(|e: String| anyhow::anyhow!(e))?;
                let output = self.headless_add_output(spec)?;
                Ok(json!({ "name": output.name() }))
            }
            ["output-remove", name] => {
                self.headless_remove_output(name)?;
                Ok(json!({}))
            }
            ["output-set", name, spec] => {
                let spec = spec.parse().map_err(|e: String| anyhow::anyhow!(e))?;
                self.headless_reconfigure(name, spec)?;
                Ok(json!({}))
            }
            ["dump", dir] => {
                let dir = Path::new(dir);
                crate::render::capture::private_dir(dir)?;
                let state = self.debug_state();
                crate::render::capture::write_private(
                    &dir.join("state.json"),
                    serde_json::to_string_pretty(&state)?.as_bytes(),
                )?;
                self.read_last_frame()?.save_png(&dir.join("frame.png"))?;
                Ok(json!({ "dir": dir }))
            }
            ["key", code, state] => {
                let code = code.parse().context("the key code is not a number")?;
                self.inject(InputEvent::Key {
                    code,
                    pressed: pressed(state)?,
                });
                Ok(json!({}))
            }
            ["pointer", x, y] => {
                self.inject(InputEvent::PointerMotion {
                    x: number(x)?,
                    y: number(y)?,
                });
                Ok(json!({}))
            }
            ["button", code, state] => {
                let button = code.parse().context("the button code is not a number")?;
                self.inject(InputEvent::PointerButton {
                    button,
                    pressed: pressed(state)?,
                });
                Ok(json!({}))
            }
            ["under", x, y] => {
                // What a press at that global point would reach, as drawn
                // now: the topmost surface whose input region holds it.
                let point = smithay::utils::Point::from((number(x)?, number(y)?));
                let Some((s, local)) = self.scene.surface_under(point) else {
                    return Ok(json!({ "under": null }));
                };
                use crate::scene::tree::Owner;
                let what = match s.owner {
                    Owner::Window(id) => json!({ "window": id.0 }),
                    Owner::Decoration(id) => json!({ "decoration": id.0 }),
                    Owner::Shell(id) => json!({ "shell": id.0 }),
                    Owner::View(id) => json!({ "view": id.0 }),
                    Owner::Layer(id) => json!({
                        "layer": id.0,
                        "namespace": self.scene.layer(id).map(|l| l.surface.namespace()),
                    }),
                    Owner::Cursor => json!({ "cursor": true }),
                    Owner::Lock => json!({ "lock": true }),
                };
                Ok(json!({ "under": what, "local": [local.x, local.y] }))
            }
            // Test hook: relative motions at a mouse's report rate
            // (`input::feed`), from a thread of their own as libinput's
            // device would make them; `status` says what was fed.
            // Test hook: frames go on (counted, presented, frame callbacks)
            // without drawing anything, or draw again.
            ["test-render", switch @ ("stub" | "draw")] if test_hooks() => {
                self.test_render_stub = *switch == "stub";
                Ok(json!({ "stub": self.test_render_stub }))
            }
            ["test-feed-motion", "status"] if test_hooks() => {
                let f = self.input.feed.state;
                Ok(json!({
                    "running": f.running,
                    "fed": f.fed,
                    "dispatches": f.dispatches,
                    "sum": f.sum,
                }))
            }
            ["test-feed-motion", "stop"] if test_hooks() => {
                self.feed_stop();
                Ok(json!({}))
            }
            ["test-feed-motion", rate, seconds, radius, rest @ ..] if test_hooks() => {
                let batch = match rest {
                    [] => 1,
                    [b] => b.parse().context("the batch is not a number")?,
                    _ => anyhow::bail!("usage: test-feed-motion RATE SECONDS RADIUS [BATCH]"),
                };
                self.feed_motion(number(rate)?, number(seconds)?, number(radius)?, batch)?;
                Ok(json!({}))
            }
            ["motion", dx, dy] => {
                let (dx, dy) = (number(dx)?, number(dy)?);
                self.inject(InputEvent::PointerRelative {
                    dx,
                    dy,
                    dx_unaccel: dx,
                    dy_unaccel: dy,
                });
                Ok(json!({}))
            }
            ["scroll", "stop"] => {
                self.inject(InputEvent::PointerAxis {
                    source: smithay::backend::input::AxisSource::Finger,
                    horizontal: 0.0,
                    vertical: 0.0,
                    v120: (None, None),
                    stop: true,
                });
                Ok(json!({}))
            }
            ["scroll", dx, dy] => {
                self.inject(InputEvent::PointerAxis {
                    source: smithay::backend::input::AxisSource::Finger,
                    horizontal: number(dx)?,
                    vertical: number(dy)?,
                    v120: (None, None),
                    stop: false,
                });
                Ok(json!({}))
            }
            ["axis", axis, value, rest @ ..] => {
                let value = number(value)?;
                let v120 = match rest {
                    [] => (value / 15.0 * 120.0).round() as i32,
                    ["v120", n] => n.parse().context("the v120 count is not a number")?,
                    _ => anyhow::bail!("usage: axis vertical|horizontal VALUE [v120 N]"),
                };
                let (horizontal, vertical, steps) = match *axis {
                    "vertical" => (0.0, value, (None, Some(v120))),
                    "horizontal" => (value, 0.0, (Some(v120), None)),
                    other => anyhow::bail!("unknown axis {other:?} (vertical or horizontal)"),
                };
                self.inject(InputEvent::PointerAxis {
                    source: smithay::backend::input::AxisSource::Wheel,
                    horizontal,
                    vertical,
                    v120: steps,
                    stop: false,
                });
                Ok(json!({}))
            }
            ["gesture", kind, phase, rest @ ..] => {
                use crate::protocol::pointer_ext::Gesture;
                let cancelled = match rest {
                    [] => false,
                    ["cancel"] => true,
                    _ if *phase != "end" => false,
                    _ => anyhow::bail!("usage: gesture KIND end [cancel]"),
                };
                let fingers = |rest: &[&str]| -> anyhow::Result<u32> {
                    match rest {
                        [n] => n.parse().context("the finger count is not a number"),
                        _ => anyhow::bail!("usage: gesture KIND begin FINGERS"),
                    }
                };
                let gesture = match (*kind, *phase, rest) {
                    ("swipe", "begin", rest) => Gesture::SwipeBegin {
                        fingers: fingers(rest)?,
                    },
                    ("swipe", "update", [dx, dy]) => {
                        let (dx, dy) = (number(dx)?, number(dy)?);
                        Gesture::SwipeUpdate {
                            dx,
                            dy,
                            dx_unaccel: dx,
                            dy_unaccel: dy,
                        }
                    }
                    ("swipe", "end", _) => Gesture::SwipeEnd { cancelled },
                    ("pinch", "begin", rest) => Gesture::PinchBegin {
                        fingers: fingers(rest)?,
                    },
                    ("pinch", "update", [dx, dy, scale, rotation]) => {
                        let (dx, dy) = (number(dx)?, number(dy)?);
                        Gesture::PinchUpdate {
                            dx,
                            dy,
                            dx_unaccel: dx,
                            dy_unaccel: dy,
                            scale: number(scale)?,
                            rotation: number(rotation)?,
                        }
                    }
                    ("pinch", "end", _) => Gesture::PinchEnd { cancelled },
                    ("hold", "begin", rest) => Gesture::HoldBegin {
                        fingers: fingers(rest)?,
                    },
                    ("hold", "end", _) => Gesture::HoldEnd { cancelled },
                    _ => anyhow::bail!(
                        "usage: gesture swipe|pinch|hold begin FINGERS | \
                         gesture swipe update DX DY | gesture pinch update DX DY SCALE ROTATION | \
                         gesture swipe|pinch|hold end [cancel]"
                    ),
                };
                self.inject(InputEvent::Gesture(gesture));
                Ok(json!({}))
            }
            ["power", state, rest @ ..] => {
                let on = match *state {
                    "on" => true,
                    "off" => false,
                    other => anyhow::bail!("{other:?} is neither on nor off"),
                };
                match rest {
                    [] if on => self.power_on_monitors("the debug socket"),
                    [] => self.power_off_monitors("the debug socket"),
                    [name] => {
                        let output = self
                            .scene
                            .output_named(name)
                            .cloned()
                            .with_context(|| format!("no output named {name} in the layout"))?;
                        anyhow::ensure!(
                            self.set_output_power(&output, on, "the debug socket"),
                            "{name} cannot be powered {state}"
                        );
                    }
                    _ => anyhow::bail!("usage: power off|on [OUTPUT]"),
                }
                Ok(json!({}))
            }
            // Test hook: the lid switch (`output::power`).
            ["switch", "lid", state] if test_hooks() => {
                let closed = match *state {
                    "closed" => true,
                    "open" => false,
                    other => anyhow::bail!("{other:?} is neither closed nor open"),
                };
                self.lid_switch(closed);
                Ok(json!({}))
            }
            ["switch", "tablet-mode", state] if test_hooks() => {
                let on = match *state {
                    "on" => true,
                    "off" => false,
                    other => anyhow::bail!("{other:?} is neither on nor off"),
                };
                self.switch_toggled(
                    "tablet-mode",
                    crate::input::switches::SwitchKind::TabletMode,
                    on,
                );
                Ok(json!({}))
            }
            ["layout", index] => {
                let index = index.parse().context("the layout is not a number")?;
                self.set_keyboard_layout(index);
                Ok(json!({}))
            }
            ["record-frames"] => {
                self.record_lock_frames();
                Ok(json!({}))
            }
            ["record-frames", "off"] => {
                self.stop_recording_lock_frames();
                Ok(json!({}))
            }
            ["recorded-frames", dir] => {
                let dir = Path::new(dir);
                crate::render::capture::private_dir(dir)?;
                let (frames, dropped) = self.take_recorded_lock_frames();
                let mut list = Vec::new();
                for (i, frame) in frames.iter().enumerate() {
                    let path = dir.join(format!("frame-{i:04}.png"));
                    frame.image.save_png(&path)?;
                    list.push(json!({
                        "path": path,
                        "output": frame.output,
                        "number": frame.number,
                        "locked": frame.locked,
                        "confirmed": frame.confirmed,
                    }));
                }
                Ok(json!({ "frames": list, "dropped": dropped }))
            }
            ["memory"] => Ok(json!({ "memory": self.memory_json() })),
            // limen's GPU memory item by item (`render::accounting`): the
            // report as JSON, or as the table people read (printed as text
            // by `limen debug NAME gpu-memory table`).
            ["gpu-memory"] => {
                self.renderer.gpu.poll();
                Ok(json!({
                    "gpu_memory": crate::render::accounting::Report::of(&self.renderer.gpu).json()
                }))
            }
            ["gpu-memory", "table"] => {
                self.renderer.gpu.poll();
                Ok(json!({
                    "table": crate::render::accounting::Report::of(&self.renderer.gpu).table()
                }))
            }
            // What woke limen and asked for frames, as counters that only
            // grow (`crate::wakes`): read twice and compare.
            ["wakes"] => Ok(self.wakes_json()),
            ["memory", "trim"] => {
                // What only makes frames cheaper goes (glass pyramids,
                // animation layers: made again when needed), and what the
                // GPU device let go of is freed first (wgpu destroys what
                // was dropped when it is next polled).
                self.backend.trim();
                self.renderer.gpu.poll();
                crate::heap::trim();
                Ok(json!({ "memory": self.memory_json() }))
            }
            [] => anyhow::bail!("empty request"),
            _ => anyhow::bail!(
                "unknown request {line:?} (state, screenshot PATH [OUTPUT], \
                 screenshot-displayed PATH [OUTPUT], \
                 screenshot-layout PATH [SCALE], dump DIR, \
                 key CODE press|release, pointer X Y, button CODE press|release, \
                 under X Y, motion DX DY, scroll DX DY, scroll stop, axis ..., gesture KIND PHASE ..., layout N, \
                 output-add SPEC, output-remove NAME, output-set NAME SPEC, \
                 power off|on [OUTPUT], record-frames [off], recorded-frames DIR, memory [trim], \
                 gpu-memory [table], wakes)"
            ),
        }
    }

    /// Whether everything has come to rest: see the module documentation.
    pub fn is_settled(&self) -> bool {
        self.frame_is_current()
            && !self.wm.in_update()
            && self.wm.held() == 0
            && self.input.hold.is_none()
            && self.input.queue.is_empty()
            && !self.input.motion.pending()
    }

    /// The scene as JSON.
    pub fn debug_state(&self) -> Value {
        // The keyboard's real focus, where keys go now: a popup that grabbed
        // the keyboard counts for the window, shell or layer surface it
        // belongs to.
        let real_focus = self
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .map(|f| f.0);
        let focus_root = real_focus.as_ref().map(|s| {
            self.popup_known(s)
                .then(|| crate::protocol::popup::popup_root(s))
                .flatten()
                .unwrap_or_else(|| s.clone())
        });
        let has_focus = |surface: &WlSurface| focus_root.as_ref() == Some(surface);
        let stacking = self.scene.stacking();
        let stack_index = |id: NodeId| stacking.iter().position(|n| *n == id);

        let windows: Vec<Value> = self
            .scene
            .toplevels()
            .map(|node| {
                let content = node.committed_size();
                let (position, size) = self.scene.drawn_box(&node.props, content);
                json!({
                    "id": node.id.0,
                    "identifier": node.identifier,
                    "app_id": node.app_id(),
                    "title": node.title(),
                    "visible": node.is_visible(),
                    "hidden": node.props.hidden,
                    "mapped": node.mapped,
                    "placement": match node.placement {
                        Placement::None => "none",
                        Placement::Fallback => "fallback",
                        Placement::Wm => "wm",
                    },
                    "rect": box_json(position, size, node.props.scale.value()[0]),
                    "target": node.props.position.target(),
                    "content": [content.w, content.h],
                    "proposed": node.proposed_size.map(|s| [s.w, s.h]),
                    "opacity": node.props.opacity.value()[0],
                    "moving": node.props.is_moving(),
                    "stack": stack_index(node.id),
                    "focused": has_focus(node.wl_surface()),
                    "content_type": crate::protocol::surface::content_type_name(
                        crate::protocol::surface::presentation_hints(node.wl_surface()).content_type,
                    ),
                    "allow_tearing": crate::protocol::surface::presentation_hints(node.wl_surface())
                        .allow_tearing,
                    "modal": crate::protocol::shell_ext::window_extras(node.wl_surface()).modal,
                    "icon": crate::protocol::shell_ext::window_extras(node.wl_surface()).icon_name,
                    "parent": node.toplevel().parent().and_then(|p| self.scene.node_for_surface(&p)).map(|id| id.0),
                    "glass": glass_json(node.wl_surface()),
                    "effects": effects_json(&node.fx),
                    // The window's own xdg_popups (menus, X11 popups through the
                    // satellite): where from the window's content origin, and
                    // how large.
                    "popups": smithay::desktop::PopupManager::popups_for_surface(node.wl_surface())
                        .map(|(p, at)| json!({
                            "at": [at.x, at.y],
                            "size": size_json(surface_size(p.wl_surface())),
                        }))
                        .collect::<Vec<_>>(),
                    "decorations": node.decorations.iter().map(|d| json!({
                        "offset": [d.offset.x, d.offset.y],
                        "above": d.above,
                        "size": size_json(surface_size(&d.surface)),
                        "glass": glass_json(&d.surface),
                        // Its xdg_popups (`get_popup`): where and how large.
                        "popups": smithay::desktop::PopupManager::popups_for_surface(&d.surface)
                            .map(|(p, at)| json!({
                                "at": [at.x, at.y],
                                "size": size_json(surface_size(p.wl_surface())),
                            }))
                            .collect::<Vec<_>>(),
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();

        let views: Vec<Value> = self
            .scene
            .views()
            .map(|view| {
                let content = self.scene.content_size(view.id);
                let (position, size) = self.scene.drawn_box(&view.props, content);
                json!({
                    "id": view.id.0,
                    "window": view.window.0,
                    "visible": self.scene.visible_surfaces().iter().any(|s| s.owner == crate::scene::tree::Owner::View(view.id)),
                    "rect": box_json(position, size, view.props.scale.value()[0]),
                    "stack": stack_index(view.id),
                })
            })
            .collect();

        let shells: Vec<Value> = self
            .scene
            .shells()
            .map(|shell| {
                let content = surface_size(&shell.surface);
                let (position, size) = self.scene.drawn_box(&shell.props, content);
                json!({
                    "id": shell.id.0,
                    "visible": shell.is_visible(),
                    "rect": box_json(position, size, shell.props.scale.value()[0]),
                    "stack": stack_index(shell.id),
                    "focused": has_focus(&shell.surface),
                    "glass": glass_json(&shell.surface),
                })
            })
            .collect();

        let layers: Vec<Value> = self
            .scene
            .layers()
            .map(|layer| {
                let cached = layer.surface.cached_state();
                json!({
                    "id": layer.id.0,
                    "namespace": layer.surface.namespace(),
                    "layer": match layer.surface.layer() {
                        Layer::Background => "background",
                        Layer::Bottom => "bottom",
                        Layer::Top => "top",
                        Layer::Overlay => "overlay",
                    },
                    "rect": rect_json(self.scene.layer_geometry(layer)),
                    "output": layer.output.name(),
                    "mapped": layer.mapped,
                    "hidden": layer.hidden,
                    "exclusive_zone": match cached.exclusive_zone {
                        ExclusiveZone::Exclusive(n) => i64::from(n),
                        ExclusiveZone::Neutral => 0,
                        ExclusiveZone::DontCare => -1,
                    },
                    "keyboard_interactivity": match cached.keyboard_interactivity {
                        KeyboardInteractivity::None => "none",
                        KeyboardInteractivity::Exclusive => "exclusive",
                        KeyboardInteractivity::OnDemand => "on_demand",
                    },
                    // Why it asks for the keyboard exclusively in vain
                    // (`input::exclusive`), and whether it is protected.
                    "exclusive_refused": self.exclusive_refused(layer),
                    "protected": self.layer_protected(layer),
                    // Whose: VictiDE's own (`ClientState::own`), a look's
                    // or a plugin's (`input::rights`), or any program's.
                    "client": if crate::input::rights::own(layer.surface.wl_surface()) {
                        "own"
                    } else if crate::input::rights::held(layer.surface.wl_surface()) {
                        "held"
                    } else {
                        "other"
                    },
                    // A look's the shell handed in as one of a look from
                    // the system's looks folder: no band for it
                    // (`input::exclusive`).
                    "system_look": crate::input::rights::system_look(layer.surface.wl_surface()),
                    "focused": has_focus(layer.surface.wl_surface()),
                    // How many popups it has open (`get_popup`, and theirs).
                    "popups": smithay::desktop::PopupManager::popups_for_surface(layer.surface.wl_surface()).count(),
                    "glass": glass_json(layer.surface.wl_surface()),
                })
            })
            .collect();

        let wm_focus = match self.input.wm_focus {
            FocusTarget::None => json!(null),
            FocusTarget::Window(id) => json!({ "window": id.0 }),
            FocusTarget::Shell(id) => json!({ "shell": id.0 }),
            FocusTarget::Layer(id) => json!({ "layer": id.0 }),
        };

        json!({
            "time_ms": self.backend.now().as_secs_f64() * 1000.0,
            "settled": self.is_settled(),
            // What `settled` waits for, each on its own (a test that waited
            // in vain says which).
            "unsettled_by": {
                "frame_not_done": !self.frame_done(),
                // Which part of `frame_done` is not.
                "frame": {
                    "outputs_behind": self
                        .scene
                        .outputs()
                        .iter()
                        .filter(|o| self.backend.output_presents(o))
                        .filter(|o| self.outputs.evaluated(o) != self.generation)
                        .map(|o| o.name())
                        .collect::<Vec<_>>(),
                    "frame_pending": self.backend.frame_pending(),
                    "cursor_motion_due": self.clients.cursor.plane.motion_due(),
                    "pointer_timer": self.materials.pointer_timer.is_some(),
                    "cursor_moved": self.input.motion.cursor_moved,
                    "animated_materials": self.materials.animated_shown(),
                    "paced_materials": self.materials.paced_shown(),
                },
                "moving": self.scene.is_moving(),
                "wm_update": self.wm.in_update(),
                "wm_held": self.wm.held(),
                "input_held": self.input.hold.is_some(),
                "input_queued": self.input.queue.len(),
                "motion_pending": self.input.motion.pending(),
            },
            "frames": self.stats.rendered,
            "motion": {
                "moving": self.scene.is_moving(),
                "unseen_frames": self.stats.unseen_motion,
                "ended_unseen": self.stats.motions_ended_unseen,
                "ended_dark": self.stats.motions_ended_dark,
                "unchanged_frames": self.stats.unchanged,
            },
            // Window animations drawn through shaders (`window_effects`).
            "effects": {
                "opening": self.scene.effects.open.len(),
                "resizing": self.scene.effects.resize.len(),
                "closing": self.scene.effects.closing.len(),
                "snapshots": self.scene.effects.snapshots(),
                // The lock's picture fading out after an unlock.
                "unlock_fade": self.scene.effects.veil.is_some(),
                "unlock_fades": self.scene.effects.veils,
                "layers": self.renderer.effects.live_layers(),
                "drawn": self.renderer.effects.drawn,
                "shaders": self.effect_shaders.status_text(),
                // Effects started at each hook (a look's or the person's).
                "started": crate::render::effects::EffectKind::HOOKS
                    .iter()
                    .map(|k| (k.name().to_owned(), json!(self.scene.effects.started[k.index()])))
                    .collect::<serde_json::Map<_, _>>(),
            },
            "backend": self.backend.describe(),
            "gpu": json!({
                "adapter": self.renderer.gpu.info.name,
                "device": self.renderer.gpu.id,
                "lost": self.renderer.gpu.is_lost(),
                "recoveries": self.gpu_recovery.recoveries,
                "attempts": self.gpu_recovery.attempts,
                "given_up": self.gpu_recovery.given_up,
                "rendered": self.stats.rendered,
                // The card out of memory (`render::memory`).
                "memory": self.renderer.memory.describe(),
                // limen's own GPU objects and the allocator's blocks.
                "objects": self.renderer.gpu.objects_json(),
            }),
            // The process's heap: malloc's counts (`heap`).
            "memory": self.memory_json(),
            "high_contrast": self.high_contrast(),
            "output": self.scene.primary_output().map(|o| self.output_json(o)),
            "outputs": self.scene.outputs().iter().map(|o| self.output_json(o)).collect::<Vec<_>>(),
            "layout": rect_json(self.scene.layout_bounds()),
            "wm": {
                "bound": self.wm.is_bound(),
                "in_update": self.wm.in_update(),
                "held": self.wm.held(),
                "focus": wm_focus,
            },
            "pointer": self.input.pointer,
            "keyboard": {
                "grabbed": self.seat.get_keyboard().is_some_and(|k| k.is_grabbed()),
                // A popup grab that holds the keyboard has a live popup.
                "grab_consistent": self.popup_grab_consistent(),
                "popup": real_focus.as_ref().is_some_and(|s| self.popup_known(s)),
                // The band that another program than VictiDE's has the
                // keys (`input::exclusive`), drawn on every output.
                "sign": self.keyboard_sign(),
                // Whose the keys are: a look's or a plugin's client
                // (`input::rights::held`), and of those one the shell handed
                // in as a built-in look's (no band for it).
                "held": real_focus.as_ref().is_some_and(crate::input::rights::held),
                "system_look": real_focus.as_ref().is_some_and(crate::input::rights::system_look),
                "layouts": self.keyboard_layouts().0,
                "active": self.keyboard_layouts().1,
                "keymap_source": self.clients.keymap_source,
                // Key remaps (`input::remap`): the table's rules, whether
                // it applies now, keys held as what a rule made them.
                "remaps": {
                    "rules": self.input.remap.rules().iter().map(|r| [r.from, u32::from(r.from_mods), r.to, u32::from(r.to_mods)]).collect::<Vec<_>>(),
                    "applies": self.remap_applies(),
                    "held": self.input.remap.held_remapped(),
                },
            },
            "gesture": self.input.gesture.as_ref().map(|g| json!({
                "binding": g.binding,
                "kind": g.kind as u32,
            })),
            "cursor": self.clients.cursor.describe(),
            "cursor_plane": self.clients.cursor.plane.describe(),
            "bells": self.clients.shell.bells,
            "xwayland": self.clients.xwayland.as_ref().map(|s| json!({
                "display": format!(":{}", s.display()),
                "pid": s.pid(),
            })),
            "stacking": stacking.iter().map(|id| id.0).collect::<Vec<_>>(),
            "windows": windows,
            "shells": shells,
            "views": views,
            "layers": layers,
            "lock": self.lock_debug_state(),
            "power": self.power_debug_state(),
            "capture": self.capture_json(),
            "gamma": self.gamma_json(),
            "taskbars": self.toplevel_management.managers(),
            "workspaces": self.workspaces.json(),
            "pointer_watches": json!({
                "watches": self.pointer_position.watches(),
                "sent": self.pointer_position.sent,
            }),
            "screen_colour": self.screen_colour.json(),
            "clients": self.clients_json(),
        })
    }
}

impl Limen {
    /// The debug state's `memory`: malloc's counts and the bytes Rust
    /// holds (`heap`), and the shm upload scratch among them.
    fn memory_json(&self) -> Value {
        let mut value = crate::heap::debug_json();
        value["upload_scratch"] = json!(self.renderer.upload_scratch_bytes());
        value
    }

    /// Every client with its live objects: in all and by interface (the
    /// ten with the most), counted now.
    fn clients_json(&self) -> Value {
        crate::protocol::limits::client_objects(&self.display_handle)
            .into_iter()
            .map(|c| {
                let data = self
                    .display_handle
                    .backend_handle()
                    .get_client_data(c.client.clone())
                    .ok()
                    .and_then(|d| d.downcast_arc::<crate::state::ClientState>().ok());
                let role = match &data {
                    Some(d) if d.privileged => "wm",
                    Some(d) if d.locker => "lock",
                    Some(d) if d.security_context.is_some() => "sandboxed",
                    Some(_) => "client",
                    None => "unknown",
                };
                json!({
                    "id": format!("{:?}", c.client),
                    "pid": c.pid,
                    "role": role,
                    "objects": c.objects,
                    "interfaces": c.interfaces.iter().map(|(name, n)| json!([name, n])).collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    /// One output in the debug state.
    fn output_json(&self, output: &smithay::output::Output) -> Value {
        let [make, model, serial] = self.backend.output_identity(output);
        let mode = output.current_mode();
        json!({
            "name": output.name(),
            "rect": rect_json(crate::output::logical_area(output)),
            "scale": output.current_scale().fractional_scale(),
            "transform": crate::output::transform_name(output.current_transform()),
            "mode": mode.map(|m| json!([m.size.w, m.size.h, m.refresh])),
            "usable_area": rect_json(self.scene.usable_area_of(output)),
            "primary": self.scene.primary_output() == Some(output),
            "make": make,
            "model": model,
            "serial": serial,
            "frames": self.backend.frames_submitted(output),
        })
    }
}

/// The committed material regions of a surface that have a shape.
fn glass_json(surface: &WlSurface) -> Value {
    current_regions(surface)
        .iter()
        .filter_map(|r| {
            let s = r.shape?;
            Some(json!({ "rect": [s.x, s.y, s.width, s.height], "opacity": r.opacity }))
        })
        .collect()
}

fn rect_json(r: Rectangle<i32, Logical>) -> Value {
    json!([r.loc.x, r.loc.y, r.size.w, r.size.h])
}

fn size_json(s: smithay::utils::Size<i32, Logical>) -> Value {
    json!([s.w, s.h])
}

/// A node's box as drawn: position rounded as the renderer rounds it, size
/// with the scale applied.
fn box_json(position: [f64; 2], size: [f64; 2], scale: f64) -> Value {
    json!([
        position[0].round(),
        position[1].round(),
        size[0] * scale,
        size[1] * scale
    ])
}

/// `limen debug NAME REQUEST...`: sends one request, prints the reply.
/// Returns whether the reply said ok.
pub fn call(name: &str, request: &str) -> anyhow::Result<bool> {
    let path = socket_path(name)?;
    if let Some(seconds) = request.strip_prefix("rates") {
        let seconds: f64 = match seconds.trim() {
            "" => 1.0,
            s => s.parse().context("rates [SECONDS]")?,
        };
        print!("{}", rates(&path, seconds.clamp(0.1, 60.0))?);
        return Ok(true);
    }
    let mut stream = crate::sockpath::connect(&path)
        .with_context(|| format!("connecting to {}", path.display()))?;
    writeln!(stream, "{request}")?;
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply)?;
    let value: Value = match serde_json::from_str(&reply) {
        Ok(value) => value,
        Err(e) => {
            print!("{reply}");
            return Err(e).context("the reply is not JSON");
        }
    };
    // A table for people is printed as text.
    match value["table"].as_str() {
        Some(table) if value["ok"] == Value::Bool(true) => print!("{table}"),
        _ => print!("{reply}"),
    }
    Ok(value["ok"] == Value::Bool(true))
}

/// One request's reply, parsed.
fn ask(path: &std::path::Path, request: &str) -> anyhow::Result<Value> {
    let mut stream = crate::sockpath::connect(path)
        .with_context(|| format!("connecting to {}", path.display()))?;
    writeln!(stream, "{request}")?;
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply)?;
    serde_json::from_str(&reply).context("the reply is not JSON")
}

/// `limen debug NAME rates [SECONDS]`: each output's refresh rate and the
/// frames it showed a second, and each client's commits and frame
/// callbacks asked a second (a scene's frames), over SECONDS (1). Two
/// readings of `wakes`; it changes nothing.
fn rates(path: &std::path::Path, seconds: f64) -> anyhow::Result<String> {
    use std::fmt::Write as _;
    let state = ask(path, "state")?;
    let before = ask(path, "wakes")?;
    let started = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
    let after = ask(path, "wakes")?;
    let t = started.elapsed().as_secs_f64();
    let per_s = |a: &Value, b: &Value| {
        (a.as_u64()
            .unwrap_or(0)
            .saturating_sub(b.as_u64().unwrap_or(0))) as f64
            / t
    };
    let mut out = String::new();
    let _ = writeln!(out, "output        refresh    frames/s");
    let empty = Vec::new();
    for o in after["outputs"].as_array().unwrap_or(&empty) {
        let name = o["name"].as_str().unwrap_or("?");
        let was = before["outputs"]
            .as_array()
            .and_then(|v| v.iter().find(|p| p["name"] == o["name"]))
            .map_or(Value::Null, |p| p["frames"].clone());
        let refresh = state["outputs"]
            .as_array()
            .and_then(|v| v.iter().find(|p| p["name"] == o["name"]))
            .and_then(|p| p["mode"][2].as_f64())
            .map_or("?".to_owned(), |mhz| format!("{:.1} Hz", mhz / 1000.0));
        let _ = writeln!(
            out,
            "{name:<13} {refresh:<10} {:>8.1}",
            per_s(&o["frames"], &was)
        );
    }
    let _ = writeln!(
        out,
        "\nclient                              commits/s  frames asked/s  pointer events/s"
    );
    let mut rows: Vec<(f64, String)> = Vec::new();
    for c in after["clients"].as_array().unwrap_or(&empty) {
        let was = before["clients"]
            .as_array()
            .and_then(|v| v.iter().find(|p| p["id"] == c["id"]))
            .cloned()
            .unwrap_or(Value::Null);
        let commits = per_s(&c["commits"], &was["commits"]);
        let asks = per_s(&c["frame_asks"], &was["frame_asks"]);
        let pointer = per_s(&c["pointer_events"], &was["pointer_events"]);
        let who = c["pid"].as_u64().map_or("?".to_owned(), |pid| {
            format!("{pid} {}", process_label(pid))
        });
        rows.push((
            commits,
            format!("{who:<35} {commits:>9.1}  {asks:>14.1}  {pointer:>16.1}"),
        ));
    }
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (_, row) in rows {
        let _ = writeln!(out, "{row}");
    }
    Ok(out)
}

/// A process as a person knows it: the scene it runs (a `.plm` among its
/// arguments), else its name.
fn process_label(pid: u64) -> String {
    let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let args: Vec<String> = args
        .split(|b| *b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let base = |a: &str| a.rsplit('/').next().unwrap_or(a).to_owned();
    let scene = args.iter().find(|a| a.ends_with(".plm")).map(|a| base(a));
    let name = args.first().map(|a| base(a)).unwrap_or_default();
    let label = match scene {
        Some(scene) => format!("{name} {scene}"),
        None => name,
    };
    label.chars().take(28).collect()
}

/// A window's effects (`scene::fx`), `null` when it has none.
fn effects_json(fx: &crate::scene::fx::WindowFx) -> serde_json::Value {
    if fx.is_none() {
        return serde_json::Value::Null;
    }
    json!({
        "radii": fx.radii,
        "outset": fx.outset,
        "shadow": fx.shadow.map(|s| json!({
            "color": s.color, "radius": s.radius, "offset": s.offset, "spread": s.spread,
        })),
        "blur": fx.blur.map(|b| json!({
            "sigma": b.sigma, "tint": b.tint, "saturation": b.saturation,
        })),
        "dim": fx.dim.map(|d| json!({ "amount": d.amount, "color": d.color })),
        "color": fx.color.map(|c| json!({
            "saturation": c.saturation, "brightness": c.brightness, "tint": c.tint,
        })),
        "shader": fx.shader,
    })
}
