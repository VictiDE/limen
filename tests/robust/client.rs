//! The fuzzing client: a raw Wayland connection with its own object table.
//! Requests are built from the protocol table (`proto`), sent as bytes, and
//! every event is decoded, so the client knows its objects (also the ones
//! the compositor creates), the serials and strings it was given, and the
//! protocol error that ends it.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    harness::Compositor,
    proto::{Iface, Ty, protocols},
    rng::Rng,
    wire::{self, Conn, Val},
};

/// Panics if `args` do not fit the signature of `msg`: a mistake of the
/// fuzzer's, not of the compositor (malformed messages are written raw).
fn check_signature(iface: &str, msg: &crate::proto::Msg, args: &[Val]) {
    let mut want = Vec::new();
    for a in &msg.args {
        match a.ty {
            Ty::New if a.iface.is_none() => want.extend(["s", "u", "n"]),
            Ty::Int => want.push("i"),
            Ty::Uint => want.push("u"),
            Ty::Fixed => want.push("f"),
            Ty::Str => want.push("s"),
            Ty::Obj => want.push("o"),
            Ty::New => want.push("n"),
            Ty::Arr => want.push("a"),
            Ty::Fd => want.push("h"),
        }
    }
    let got: Vec<&str> = args
        .iter()
        .map(|v| match v {
            Val::I(_) => "i",
            Val::U(_) => "u",
            Val::F(_) => "f",
            Val::S(_) => "s",
            Val::O(_) => "o",
            Val::N(_) => "n",
            Val::A(_) => "a",
            Val::H(_) => "h",
        })
        .collect();
    assert_eq!(got, want, "arguments of {iface}.{}", msg.name);
}

/// `LIMEN_FUZZ_TRACE=1`: every request as it is sent, on stderr (for a
/// crash that leaves no panic message, such as a signal).
fn trace_to_stderr() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LIMEN_FUZZ_TRACE").is_some())
}

/// The longest one turn of the compositor's loop may take while a client
/// fuzzes it. Software Vulkan renders slowly on a busy host, so this is
/// generous; a hang shows as a turn far beyond it.
pub fn dispatch_bound() -> Duration {
    std::env::var("LIMEN_FUZZ_DISPATCH_BOUND_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(10))
}

#[derive(Debug, Default, Clone)]
pub struct Info {
    /// The object the request that made this one was sent to.
    pub creator: u32,
    /// The object arguments of that request.
    pub refs: Vec<u32>,
    /// The last configure serial not yet acked (xdg_surface, layer, lock
    /// surfaces).
    pub configure: Option<u32>,
    /// A size the compositor asked for (configure, capture constraints,
    /// screencopy `buffer`).
    pub size: Option<(i32, i32)>,
    /// An shm format the compositor offered (capture constraints).
    pub format: Option<u32>,
    /// Constraints are complete (`done`).
    pub ready: bool,
}

#[derive(Debug, Clone)]
pub struct Obj {
    pub iface: &'static Iface,
    pub version: u32,
    /// Not destroyed (by a destructor request or a destructor event).
    pub alive: bool,
    pub info: Info,
}

/// A protocol error the compositor sent.
#[derive(Debug, Clone)]
pub struct ProtocolError {
    pub object: u32,
    pub interface: String,
    pub code: u32,
    pub message: String,
    /// The error's name in the interface's `error` enum; `None` if it has
    /// none of that value (a wl_display error, or a wrong one).
    pub name: Option<&'static str>,
    /// The last request sent, for the coverage of errors.
    pub after: String,
}

impl ProtocolError {
    /// Whether the error is one the protocol defines: an entry of the
    /// object's interface's `error` enum, or one of wl_display's generic
    /// errors (posted on any object by the protocol library).
    pub fn is_defined(&self) -> bool {
        self.name.is_some() || self.code <= 3
    }
}

pub struct Fuzzer {
    pub conn: Conn,
    pub rng: Rng,
    pub objects: BTreeMap<u32, Obj>,
    free_ids: BTreeSet<u32>,
    next_id: u32,
    pub registry: Option<u32>,
    /// Globals: name, interface, version.
    pub globals: Vec<(u32, String, u32)>,
    pub serials: VecDeque<u32>,
    /// Strings the compositor sent, by argument name (tokens, handles,
    /// mime types, identifiers).
    pub strings: BTreeMap<&'static str, Vec<Vec<u8>>>,
    pub trace: VecDeque<String>,
    pub trace_len: usize,
    /// Requests sent, per interface and request.
    pub coverage: BTreeMap<(&'static str, &'static str), u64>,
    pub error: Option<ProtocolError>,
    /// Events whose sender or body made no sense.
    pub bad_events: Vec<String>,
    /// fds the client keeps open until it goes (other ends, received fds).
    pub kept: Vec<OwnedFd>,
    /// Memfds of shm pools: fd and size, so that they can be shrunk.
    pub memfds: Vec<(OwnedFd, u64)>,
    pub events: u64,
    /// Events received, per interface and event.
    pub seen: BTreeMap<(&'static str, &'static str), u64>,
    pub requests: u64,
    /// The longest dispatch seen.
    pub slowest: Duration,
    pub label: String,
    pub runtime_dir: PathBuf,
    /// The request whose arguments the generator is making, and the
    /// object it goes to.
    pub building: &'static str,
    pub target: Option<u32>,
    /// The generator found no object for an argument: the request is not
    /// sent.
    pub missing: bool,
    /// A null string went where the protocol allows none.
    pub sent_null_string: bool,
    /// Interfaces whose name starts with this get ten times the turns.
    pub focus: Option<&'static str>,
    /// Requests never sent at random.
    pub never: Vec<(&'static str, &'static str)>,
    /// The name of the memfds it makes (`fuzz-pool`), to tell whose an fd
    /// the compositor still holds is.
    pub memfd_name: &'static str,
}

impl Fuzzer {
    pub fn connect(socket: &Path, seed: u64, label: &str, runtime_dir: &Path) -> Self {
        let conn = Conn::connect(socket).expect("connecting the fuzz client");
        Self::with_conn(conn, seed, label, runtime_dir)
    }

    pub fn with_conn(conn: Conn, seed: u64, label: &str, runtime_dir: &Path) -> Self {
        let p = protocols();
        let mut objects = BTreeMap::new();
        objects.insert(
            1,
            Obj {
                iface: p.get("wl_display").unwrap(),
                version: 1,
                alive: true,
                info: Info::default(),
            },
        );
        Self {
            conn,
            rng: Rng::new(seed),
            objects,
            free_ids: BTreeSet::new(),
            next_id: 2,
            registry: None,
            globals: Vec::new(),
            serials: VecDeque::new(),
            strings: BTreeMap::new(),
            trace: VecDeque::new(),
            trace_len: 400,
            coverage: BTreeMap::new(),
            error: None,
            bad_events: Vec::new(),
            kept: Vec::new(),
            memfds: Vec::new(),
            events: 0,
            seen: BTreeMap::new(),
            requests: 0,
            slowest: Duration::ZERO,
            label: label.to_string(),
            runtime_dir: runtime_dir.to_path_buf(),
            building: "",
            target: None,
            missing: false,
            sent_null_string: false,
            focus: None,
            never: Vec::new(),
            memfd_name: "fuzz-pool",
        }
    }

    /// The connection is over (an error, or the compositor closed it).
    pub fn dead(&self) -> bool {
        self.error.is_some() || self.conn.eof
    }

    pub fn alloc_id(&mut self) -> u32 {
        if let Some(id) = self.free_ids.pop_first() {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn alive(&self, id: u32) -> bool {
        self.objects.get(&id).is_some_and(|o| o.alive)
    }

    pub fn iface_of(&self, id: u32) -> Option<&'static str> {
        self.objects.get(&id).map(|o| o.iface.name)
    }

    /// Live objects of `iface`.
    pub fn live(&self, iface: &str) -> Vec<u32> {
        self.objects
            .iter()
            .filter(|(_, o)| o.alive && o.iface.name == iface)
            .map(|(id, _)| *id)
            .collect()
    }

    pub fn any_live(&mut self, iface: &str) -> Option<u32> {
        let ids = self.live(iface);
        (!ids.is_empty()).then(|| *self.rng.pick(&ids))
    }

    pub fn note(&mut self, line: String) {
        if trace_to_stderr() {
            eprintln!("{line}");
        }
        if self.trace.len() >= self.trace_len {
            self.trace.pop_front();
        }
        self.trace.push_back(line);
    }

    /// Sends request `name` to `object`. `Val::N(0)` arguments get a fresh
    /// id (the created object's interface from the protocol, or from the
    /// preceding string for `wl_registry.bind`). Returns the first new id.
    /// Unknown requests (older versions) are skipped: `None`.
    pub fn req(&mut self, object: u32, name: &str, args: Vec<Val>) -> Option<u32> {
        let obj = self.objects.get(&object)?.clone();
        let (opcode, msg) = obj.iface.request(name)?;
        self.send(object, &obj, opcode, msg.name, args)
    }

    /// Sends request number `opcode` of the object's interface.
    pub fn send_opcode(&mut self, object: u32, opcode: u16, args: Vec<Val>) -> Option<u32> {
        let obj = self.objects.get(&object)?.clone();
        let name = obj.iface.requests.get(opcode as usize)?.name;
        self.send(object, &obj, opcode, name, args)
    }

    fn send(
        &mut self,
        object: u32,
        obj: &Obj,
        opcode: u16,
        name: &'static str,
        mut args: Vec<Val>,
    ) -> Option<u32> {
        let p = protocols();
        let msg = &obj.iface.requests[opcode as usize];
        check_signature(obj.iface.name, msg, &args);
        if std::mem::take(&mut self.missing) {
            // An object argument the generator could not provide.
            return None;
        }
        let mut created = None;
        let mut refs = Vec::new();
        // The interface of an untyped new_id: the string before it.
        let mut untyped: Option<(&'static Iface, u32)> = None;
        if msg.untyped_new_id()
            && args.len() >= 3
            && let (Some(name), Some(version)) = (args[1].as_str(), args[2].as_u32())
        {
            untyped = p.get(&name).map(|i| (i, version));
        }
        // Allocate new ids first.
        let mut new_index = 0;
        for arg in args.iter_mut() {
            match arg {
                Val::N(id) => {
                    if *id == 0 {
                        *id = self.alloc_id();
                    }
                    let new_id = *id;
                    let typed = msg
                        .args
                        .iter()
                        .filter(|a| a.ty == Ty::New)
                        .nth(new_index)
                        .and_then(|a| a.iface)
                        .and_then(|i| p.get(i));
                    new_index += 1;
                    let (iface, version) = match (typed, untyped) {
                        (Some(i), _) => (i, obj.version),
                        (None, Some((i, v))) => (i, v),
                        // An untyped id of an unknown interface: the object
                        // still takes the id.
                        (None, None) => (p.get("wl_callback").unwrap(), 1),
                    };
                    self.objects.insert(
                        new_id,
                        Obj {
                            iface,
                            version,
                            alive: true,
                            info: Info {
                                creator: object,
                                ..Info::default()
                            },
                        },
                    );
                    created.get_or_insert(new_id);
                }
                Val::O(id) if *id != 0 => refs.push(*id),
                _ => {}
            }
        }
        if let Some(id) = created
            && let Some(o) = self.objects.get_mut(&id)
        {
            o.info.refs = refs;
        }
        let line = format!(
            "{} @{object} {}.{}({})",
            self.label,
            obj.iface.name,
            name,
            args.iter().map(Val::short).collect::<Vec<_>>().join(", ")
        );
        self.note(line);
        *self.coverage.entry((obj.iface.name, name)).or_default() += 1;
        self.requests += 1;
        if msg.destructor
            && let Some(o) = self.objects.get_mut(&object)
        {
            o.alive = false;
        }
        let (bytes, fds) = wire::encode(object, opcode, args);
        self.conn.queue(bytes, fds);
        created
    }

    /// Flushes, lets the compositor run one turn, and reads and handles
    /// what it sent. Checks how long the turn took.
    pub fn pump(&mut self, compositor: &mut Compositor) {
        for _ in 0..1000 {
            match self.conn.flush() {
                Ok(true) => break,
                Ok(false) => {
                    // The socket is full: the compositor reads it in its
                    // turn.
                    self.turn(compositor);
                    self.read_events();
                    if self.dead() {
                        return;
                    }
                }
                Err(_) => {
                    self.conn.eof = true;
                    break;
                }
            }
        }
        self.turn(compositor);
        self.read_events();
    }

    /// One turn of the compositor, timed.
    pub fn turn(&mut self, compositor: &mut Compositor) {
        let started = Instant::now();
        compositor.dispatch(Duration::ZERO);
        let took = started.elapsed();
        self.slowest = self.slowest.max(took);
        // `LIMEN_FUZZ_SLOW_MS`: name every turn slower than that, with the
        // requests before it (finding what a slow turn was).
        if let Some(slow) = std::env::var("LIMEN_FUZZ_SLOW_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            && took >= Duration::from_millis(slow)
        {
            let tail: Vec<&String> = self.trace.iter().rev().take(12).collect();
            eprintln!(
                "slow turn: {took:?} after (newest first):\n  {}",
                tail.iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join("\n  ")
            );
        }
        assert!(
            took <= dispatch_bound(),
            "one turn of the compositor took {took:?}\n{}",
            self.trace_text()
        );
    }

    /// Sends a `wl_display.sync` and pumps until it is answered (or the
    /// connection ends). Returns false if the compositor never answered in
    /// `timeout` — a hang, or a client the compositor no longer reads.
    pub fn roundtrip(&mut self, compositor: &mut Compositor, timeout: Duration) -> bool {
        if self.dead() {
            return true;
        }
        let Some(cb) = self.req(1, "sync", vec![Val::N(0)]) else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while self.alive(cb) && !self.dead() {
            if Instant::now() > deadline {
                return false;
            }
            self.pump(compositor);
        }
        true
    }

    pub fn trace_text(&self) -> String {
        let mut s = String::from("--- last requests ---\n");
        for line in &self.trace {
            s.push_str(line);
            s.push('\n');
        }
        s
    }

    pub fn read_events(&mut self) {
        if self.conn.read().is_err() {
            self.conn.eof = true;
        }
        while let Some((id, opcode, body)) = self.conn.next_message() {
            self.events += 1;
            self.handle_event(id, opcode, &body);
        }
    }

    fn handle_event(&mut self, id: u32, opcode: u16, body: &[u8]) {
        let p = protocols();
        let Some(obj) = self.objects.get(&id).cloned() else {
            self.bad_events
                .push(format!("event {opcode} from unknown object {id}"));
            return;
        };
        let Some(msg) = obj.iface.events.get(opcode as usize) else {
            self.bad_events.push(format!(
                "unknown event {opcode} of {} @{id}",
                obj.iface.name
            ));
            return;
        };
        let Some(args) = wire::decode(msg, body, &mut self.conn.in_fds) else {
            self.bad_events.push(format!(
                "{}.{} @{id} does not fit its signature ({} bytes)",
                obj.iface.name,
                msg.name,
                body.len()
            ));
            return;
        };
        *self.seen.entry((obj.iface.name, msg.name)).or_default() += 1;
        // Compositor-made objects.
        for (a, v) in msg.args.iter().zip(&args) {
            if let (Ty::New, Val::N(new_id)) = (a.ty, v) {
                let iface = a
                    .iface
                    .and_then(|i| p.get(i))
                    .unwrap_or(p.get("wl_callback").unwrap());
                self.objects.insert(
                    *new_id,
                    Obj {
                        iface,
                        version: obj.version,
                        alive: true,
                        info: Info {
                            creator: id,
                            ..Info::default()
                        },
                    },
                );
            }
            if a.name == "serial"
                && let Val::U(s) = v
            {
                if self.serials.len() >= 16 {
                    self.serials.pop_front();
                }
                self.serials.push_back(*s);
            }
            if let Val::S(Some(s)) = v
                && matches!(
                    a.name,
                    "token" | "handle" | "mime_type" | "identifier" | "name" | "app_id"
                )
            {
                let pool = self.strings.entry(a.name).or_default();
                if pool.len() >= 16 {
                    pool.remove(0);
                }
                pool.push(s.clone());
            }
        }
        let iface = obj.iface.name;
        match (iface, msg.name) {
            ("wl_display", "error") => {
                let object = args[0].as_u32().unwrap_or(0);
                let code = args[1].as_u32().unwrap_or(0);
                let message = args[2].as_str().unwrap_or_default();
                let object_iface = self.objects.get(&object).map(|o| o.iface);
                let error = ProtocolError {
                    object,
                    interface: object_iface.map(|i| i.name.to_string()).unwrap_or_default(),
                    code,
                    message,
                    name: object_iface.and_then(|i| i.error_name(code)),
                    after: self.trace.back().cloned().unwrap_or_default(),
                };
                self.note(format!(
                    "{} <- error on {} @{object}: {code} ({}) {}",
                    self.label,
                    error.interface,
                    error.name.unwrap_or("?"),
                    error.message
                ));
                self.error = Some(error);
            }
            ("wl_display", "delete_id") => {
                let gone = args[0].as_u32().unwrap_or(0);
                if self.objects.remove(&gone).is_some() && gone < 0xff00_0000 {
                    self.free_ids.insert(gone);
                }
            }
            ("wl_registry", "global") => {
                let name = args[0].as_u32().unwrap_or(0);
                let interface = args[1].as_str().unwrap_or_default();
                let version = args[2].as_u32().unwrap_or(0);
                self.globals.push((name, interface, version));
            }
            ("wl_registry", "global_remove") => {
                let name = args[0].as_u32().unwrap_or(0);
                self.globals.retain(|g| g.0 != name);
            }
            ("xdg_surface", "configure") => {
                let serial = args[0].as_u32();
                self.info_mut(id).configure = serial;
            }
            ("xdg_toplevel", "configure") | ("xdg_popup", "configure") => {
                let (w, h) = match iface {
                    "xdg_popup" => (args[2].as_i32(), args[3].as_i32()),
                    _ => (args[0].as_i32(), args[1].as_i32()),
                };
                if let (Some(w), Some(h)) = (w, h) {
                    self.info_mut(id).size = Some((w, h));
                }
            }
            ("zwlr_layer_surface_v1", "configure")
            | ("ext_session_lock_surface_v1", "configure") => {
                let serial = args[0].as_u32();
                let w = args[1].as_i32().unwrap_or(0);
                let h = args[2].as_i32().unwrap_or(0);
                let info = self.info_mut(id);
                info.configure = serial;
                info.size = Some((w, h));
            }
            ("ext_image_copy_capture_session_v1", "buffer_size") => {
                let w = args[0].as_i32().unwrap_or(0);
                let h = args[1].as_i32().unwrap_or(0);
                self.info_mut(id).size = Some((w, h));
            }
            ("ext_image_copy_capture_session_v1", "shm_format") => {
                let f = args[0].as_u32();
                self.info_mut(id).format = f;
            }
            ("ext_image_copy_capture_session_v1", "done")
            | ("ext_image_copy_capture_cursor_session_v1", "done") => {
                self.info_mut(id).ready = true;
            }
            ("zwlr_screencopy_frame_v1", "buffer") => {
                let info = self.info_mut(id);
                info.format = args[0].as_u32();
                info.size = Some((args[1].as_i32().unwrap_or(0), args[2].as_i32().unwrap_or(0)));
            }
            ("zwlr_screencopy_frame_v1", "buffer_done") => self.info_mut(id).ready = true,
            // The window manager's update is open (`ready`) until it
            // finishes it.
            ("limen_window_manager_v1", "update_start") => self.info_mut(id).ready = true,
            _ => {}
        }
        // fds handed to the client: data to send (selections), keymaps,
        // format tables, icons. Some are written to, some kept, most
        // closed.
        for v in args {
            if let Val::H(fd) = v {
                match self.rng.below(4) {
                    0 => self.kept.push(fd),
                    1 => {
                        let mut f = std::fs::File::from(fd);
                        let _ = std::io::Write::write_all(&mut f, b"fuzz data");
                    }
                    _ => drop(fd),
                }
            }
        }
        if msg.destructor
            && let Some(o) = self.objects.get_mut(&id)
        {
            o.alive = false;
        }
    }

    pub fn info_mut(&mut self, id: u32) -> &mut Info {
        &mut self
            .objects
            .get_mut(&id)
            .expect("an object of an event")
            .info
    }

    pub fn info(&self, id: u32) -> Info {
        self.objects
            .get(&id)
            .map(|o| o.info.clone())
            .unwrap_or_default()
    }

    /// The registry, made on first use.
    pub fn get_registry(&mut self) -> u32 {
        // Unless it was destroyed (`wl_fixes.destroy_registry`).
        if let Some(r) = self.registry
            && self.alive(r)
        {
            return r;
        }
        // A new registry announces every global again.
        self.globals.clear();
        // A missing object argument noted for a request the generator then
        // dropped is not this request's (it has none).
        self.missing = false;
        let r = self.req(1, "get_registry", vec![Val::N(0)]).unwrap();
        self.registry = Some(r);
        r
    }

    /// Binds the global `interface` (its version, capped by what the
    /// table knows); `None` if there is none.
    pub fn bind(&mut self, interface: &str) -> Option<u32> {
        let registry = self.get_registry();
        let (name, iface, version) = self.globals.iter().find(|g| g.1 == interface).cloned()?;
        let known = protocols().get(&iface)?.version;
        let version = version.min(known);
        self.req(
            registry,
            "bind",
            vec![
                Val::U(name),
                Val::S(Some(iface.into_bytes())),
                Val::U(version),
                Val::N(0),
            ],
        )
    }

    /// A bound global of `interface`, binding it if needed.
    pub fn global(&mut self, interface: &str) -> Option<u32> {
        self.live(interface)
            .first()
            .copied()
            .or_else(|| self.bind(interface))
    }
}
