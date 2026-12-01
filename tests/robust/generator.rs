//! What the fuzzer sends: random requests with arguments that suit their
//! names (hostile sizes and coordinates, serials the compositor gave, live
//! objects of the right interface, sometimes the wrong one), and motifs:
//! short sequences that build the state random requests rarely reach (a
//! mapped window, a layer surface, a capture with a fitting buffer, an shm
//! pool shrunk under a buffer), each followed by more random requests.

use std::os::fd::{AsFd, OwnedFd};

use crate::{
    client::Fuzzer,
    proto::{Arg, Iface, Msg, Ty, protocols},
    wire::Val,
};

/// `self.req` with the arguments evaluated first (they may use the
/// generator).
macro_rules! rq {
    ($s:ident, $o:expr, $n:expr, $a:expr) => {{
        let args = $a;
        let object = $o;
        $s.req(object, $n, args)
    }};
}

/// How hostile the generator is.
#[derive(Debug, Clone, Copy)]
pub struct Mix {
    /// Probability that an argument gets an absurd value.
    pub absurd: f64,
    /// Probability of a request that is sure to end the connection (a
    /// wrong object type, an unknown object, a request of a later version).
    pub fatal: f64,
}

impl Default for Mix {
    fn default() -> Self {
        Self {
            absurd: 0.1,
            fatal: 0.002,
        }
    }
}

/// Requests that give a surface argument a role.
const ROLE_REQUESTS: &[&str] = &[
    "get_xdg_surface",
    "get_layer_surface",
    "get_subsurface",
    "get_lock_surface",
    "get_input_popup_surface",
    "get_shell_surface",
    "get_decoration",
];

/// Interfaces the fuzzer never sends random requests to: wl_display
/// (`sync` and `get_registry` come from the motifs).
const SKIP: &[&str] = &["wl_display"];

/// Interfaces that get more turns: the ones with the most of limen's own
/// code behind them.
fn weight(iface: &str) -> u32 {
    match iface {
        "wl_surface" | "xdg_toplevel" | "xdg_surface" | "xdg_popup" | "xdg_positioner" => 4,
        "zwlr_layer_surface_v1" | "wl_subsurface" | "wp_viewport" => 3,
        "ext_image_copy_capture_session_v1" | "ext_image_copy_capture_frame_v1" => 3,
        "zwlr_screencopy_frame_v1" | "ext_session_lock_v1" | "limen_material_region_v1" => 3,
        "wl_registry" | "wl_callback" | "wl_output" => 1,
        _ => 2,
    }
}

impl Fuzzer {
    /// One step: a motif, a random request, a destructor, or the
    /// compositor's answer to a configure.
    pub fn step(&mut self, mix: Mix) {
        match self.rng.weighted(&[55, 22, 8, 15]) {
            0 => self.random_request(mix),
            1 => self.motif(mix),
            2 => self.destroy_something(),
            _ => self.autopilot(),
        }
    }

    /// A random request on a random live object; interfaces are chosen
    /// first, so that every interface with objects gets turns.
    pub fn random_request(&mut self, mix: Mix) {
        let mut ifaces: Vec<&'static str> = self
            .objects
            .values()
            .filter(|o| o.alive && !SKIP.contains(&o.iface.name) && !o.iface.requests.is_empty())
            .map(|o| o.iface.name)
            .collect();
        ifaces.sort_unstable();
        ifaces.dedup();
        if ifaces.is_empty() {
            self.motif(mix);
            return;
        }
        let weights: Vec<u32> = ifaces
            .iter()
            .map(|i| match self.focus {
                Some(prefix) if i.starts_with(prefix) => 10 * weight(i),
                _ => weight(i),
            })
            .collect();
        let iface = ifaces[self.rng.weighted(&weights)];
        let id = self.any_live(iface).unwrap();
        let obj = self.objects[&id].clone();
        let never = self.never.clone();
        let candidates: Vec<usize> = obj
            .iface
            .requests
            .iter()
            .enumerate()
            .filter(|(_, m)| !never.contains(&(obj.iface.name, m.name)))
            .filter(|(_, m)| m.since <= obj.version || self.rng.chance(mix.fatal))
            .map(|(i, _)| i)
            .collect();
        if candidates.is_empty() {
            return;
        }
        let opcode = *self.rng.pick(&candidates);
        let msg = &obj.iface.requests[opcode];
        // Destructors are the destroy step's; here mostly the others.
        if msg.destructor && self.rng.chance(0.7) {
            return;
        }
        self.target = Some(id);
        let args = self.args_for(obj.iface, msg, mix);
        self.target = None;
        self.send_opcode(id, opcode as u16, args);
    }

    /// Arguments for `msg` of `iface`.
    pub fn args_for(&mut self, iface: &'static Iface, msg: &Msg, mix: Mix) -> Vec<Val> {
        if msg.untyped_new_id() {
            return self.bind_args(mix);
        }
        self.building = msg.name;
        msg.args
            .iter()
            .map(|a| self.value_for(iface, a, mix))
            .collect()
    }

    /// `wl_registry.bind` of a random global, sometimes with a bad version
    /// or interface.
    fn bind_args(&mut self, mix: Mix) -> Vec<Val> {
        if self.globals.is_empty() {
            return vec![
                Val::U(1),
                Val::S(Some(b"wl_compositor".to_vec())),
                Val::U(1),
                Val::N(0),
            ];
        }
        let (name, iface, version) = self.rng.pick(&self.globals).clone();
        let known = protocols().get(&iface).map(|i| i.version).unwrap_or(1);
        let mut v = version.min(known);
        if self.rng.chance(mix.fatal) {
            v = *self.rng.pick(&[0, version + 1, u32::MAX]);
        }
        let iface = if self.rng.chance(mix.fatal) {
            b"wl_nonexistent".to_vec()
        } else {
            iface.into_bytes()
        };
        vec![Val::U(name), Val::S(Some(iface)), Val::U(v), Val::N(0)]
    }

    pub fn value_for(&mut self, owner: &'static Iface, arg: &Arg, mix: Mix) -> Val {
        let absurd = self.rng.chance(mix.absurd);
        match arg.ty {
            Ty::Int => Val::I(self.int_for(arg.name, absurd)),
            Ty::Uint => Val::U(self.uint_for(owner, arg, absurd)),
            Ty::Fixed => Val::F(self.fixed_for(arg.name, absurd)),
            Ty::Str => self.string_for(arg, absurd, mix),
            Ty::Obj => Val::O(self.object_for(arg, mix)),
            Ty::New => Val::N(0),
            Ty::Arr => Val::A(self.array_for(arg.name)),
            Ty::Fd => Val::H(self.fd_for(arg.name)),
        }
    }

    fn int_for(&mut self, name: &str, absurd: bool) -> i32 {
        if absurd {
            return *self.rng.pick(&[
                i32::MIN,
                i32::MAX,
                -1,
                0,
                i32::MIN + 1,
                i32::MAX - 1,
                1 << 30,
                -(1 << 30),
                0x7fff,
                -0x8000,
                65536,
            ]);
        }
        let r = &mut self.rng;
        match name {
            "x" | "y" | "dx" | "dy" | "sx" | "sy" | "x_offset" | "y_offset" => {
                *r.pick(&[0, 1, -1, 10, 100, -100, 500, 2000, -5000]) + r.range(-50, 50) as i32
            }
            "width" | "height" | "w" | "h" => *r.pick(&[0, 1, 2, 16, 64, 100, 300, 640, 4096, -1]),
            "stride" => *r.pick(&[0, 4, 256, 400, 1024, 1200, 2560, 16384, -4]),
            "offset" => *r.pick(&[0, 0, 0, 4, 4096, 65536, -1]),
            "size" => *r.pick(&[0, 1, 4096, 65536, 1 << 20, 1 << 22, -1]),
            "scale" => *r.pick(&[1, 1, 2, 3, 0, -1, 120]),
            "transform" => r.range(-1, 9) as i32,
            "zone" | "exclusive_zone" => *r.pick(&[0, -1, 10, 30, 1000, 100_000]),
            "top" | "bottom" | "left" | "right" => *r.pick(&[0, 5, -5, 100, 10_000]),
            _ => r.range(-10, 1000) as i32,
        }
    }

    fn uint_for(&mut self, owner: &'static Iface, arg: &Arg, absurd: bool) -> u32 {
        // The serial of the object's own configure, mostly.
        if arg.name == "serial"
            && self.building == "ack_configure"
            && let Some(serial) = self.target.and_then(|t| self.info(t).configure)
            && self.rng.chance(0.9)
        {
            return serial;
        }
        if arg.name == "serial" && !self.serials.is_empty() && !absurd {
            let i = self.rng.below(self.serials.len());
            return self.serials[i];
        }
        if let Some(e) = arg
            .enum_ref
            .and_then(|r| protocols().enum_for(owner, r))
            .filter(|e| !e.entries.is_empty())
        {
            if !absurd {
                if e.bitfield {
                    let mut v = 0;
                    for _ in 0..self.rng.range(0, 3) {
                        v |= self.rng.pick(&e.entries).0;
                    }
                    return v;
                }
                return self.rng.pick(&e.entries).0;
            }
            return *self.rng.pick(&[u32::MAX, 0, 0x8000_0000, 999, 1 << 20]);
        }
        if absurd {
            return *self
                .rng
                .pick(&[u32::MAX, 0, 0x8000_0000, 0x7fff_ffff, 1, 0xdead_beef]);
        }
        let r = &mut self.rng;
        match arg.name {
            "format" => *r.pick(&[0, 1, 0x3432_5241, 0x3432_5258, 0x3432_4241, 0x3032_3441]),
            "width" | "height" => *r.pick(&[1, 16, 64, 100, 256, 1000]),
            "scale" => *r.pick(&[120, 240, 180, 0, 1]),
            "time" => r.u32(),
            "key" | "keycode" => r.range(1, 120) as u32,
            "state" => r.range(0, 2) as u32,
            "modifier_hi" | "modifier_lo" => *r.pick(&[0, 0, 0x00ff_ffff, u32::MAX]),
            "point_hi" | "point_lo" => *r.pick(&[0, 1, 2, 100, u32::MAX]),
            "duration" => *r.pick(&[0, 1, 100, 300, 10_000]),
            "keysym" => *r.pick(&[0x61, 0xff0d, 0xffe1, 0]),
            "button" => *r.pick(&[0x110, 0x111, 0x112, 0]),
            _ => r.range(0, 8) as u32,
        }
    }

    fn fixed_for(&mut self, name: &str, absurd: bool) -> i32 {
        if absurd {
            return *self
                .rng
                .pick(&[i32::MIN, i32::MAX, -1, 0, 1, -256, i32::MIN + 1]);
        }
        let r = &mut self.rng;
        let v: f64 = match name {
            "opacity" | "amount" | "intensity" | "alpha" | "saturation" | "vibrance" => {
                *r.pick(&[0.0, 0.5, 1.0, 2.0, -1.0])
            }
            "scale" => *r.pick(&[1.0, 0.5, 2.0, 0.0, -1.0, 100.0]),
            "x" | "y" | "dx" | "dy" => *r.pick(&[0.0, 10.5, -10.5, 1000.0, -1e5]),
            "width" | "height" => *r.pick(&[0.0, 1.0, 64.0, 100.5, -1.0, 1e5]),
            _ => (r.range(-1000, 1000) as f64) / 7.0,
        };
        (v * 256.0) as i32
    }

    fn string_for(&mut self, arg: &Arg, absurd: bool, mix: Mix) -> Val {
        if arg.nullable && self.rng.chance(0.15) {
            return Val::S(None);
        }
        if !arg.nullable && self.rng.chance(mix.fatal) {
            // wayland-rs panics on this (see `crate::guard` in limen); the
            // session checks that the guard caught it.
            self.sent_null_string = true;
            return Val::S(None);
        }
        if let Some(pool) = self.strings.get(arg.name).filter(|p| !p.is_empty())
            && self.rng.chance(0.6)
        {
            let i = self.rng.below(pool.len());
            return Val::S(Some(pool[i].clone()));
        }
        if absurd {
            let s = match self.rng.below(5) {
                0 => Vec::new(),
                1 => vec![b'x'; 3000],
                2 => vec![0xff, 0xfe, 0x80, b'a'],
                3 => "é💥\u{202e}".as_bytes().to_vec(),
                _ => vec![b'a'; 1000],
            };
            return Val::S(Some(s));
        }
        let words: &[&str] = match arg.name {
            "mime_type" => &[
                "text/plain",
                "text/plain;charset=utf-8",
                "image/png",
                "x/fuzz",
            ],
            "app_id" => &["fuzz", "bystander", "org.fuzz.App", ""],
            "namespace" => &["panel", "notifications", "wallpaper", "fuzz"],
            "title" => &["Fuzz", "a title", ""],
            _ => &["fuzz", "a", "test", "x y z"],
        };
        Val::S(Some(self.rng.pick(words).as_bytes().to_vec()))
    }

    fn object_for(&mut self, arg: &Arg, mix: Mix) -> u32 {
        if arg.nullable && self.rng.chance(0.15) {
            return 0;
        }
        if self.rng.chance(mix.fatal) {
            // An object that is not there, or of another interface.
            return match self.rng.below(3) {
                0 => 0,
                1 => 0x00ab_cdef,
                _ => *self.objects.keys().last().unwrap_or(&1),
            };
        }
        // A surface that gets a role: a new one, mostly (a surface with a
        // role already is an error that ends the client).
        if arg.iface == Some("wl_surface")
            && ROLE_REQUESTS.contains(&self.building)
            && self.rng.chance(0.97)
            && let Some(s) = self.surface()
        {
            return s;
        }
        match arg.iface {
            Some(iface) => match self.any_live(iface) {
                Some(id) => id,
                None if arg.nullable => 0,
                // None there: make one, or skip the request.
                None => self.ensure(iface).unwrap_or_else(|| {
                    self.missing = true;
                    0
                }),
            },
            None => {
                let ids: Vec<u32> = self
                    .objects
                    .iter()
                    .filter(|(_, o)| o.alive)
                    .map(|(id, _)| *id)
                    .collect();
                *self.rng.pick(&ids)
            }
        }
    }

    /// A new object of `iface` for an argument that needs one, made the
    /// way a client would; `None` for interfaces only the compositor
    /// makes.
    pub fn ensure(&mut self, iface: &str) -> Option<u32> {
        match iface {
            "wl_surface" => self.surface(),
            "wl_region" => {
                let c = self.global("wl_compositor")?;
                rq!(self, c, "create_region", vec![Val::N(0)])
            }
            "wl_buffer" => self.shm_buffer(64, 64, 0),
            "xdg_positioner" => {
                let w = self.global("xdg_wm_base")?;
                let p = rq!(self, w, "create_positioner", vec![Val::N(0)])?;
                rq!(self, p, "set_size", vec![Val::I(40), Val::I(30)]);
                rq!(
                    self,
                    p,
                    "set_anchor_rect",
                    vec![Val::I(0), Val::I(0), Val::I(10), Val::I(10)]
                );
                Some(p)
            }
            "xdg_surface" => self.toplevel("fuzz").map(|t| t.1),
            "xdg_toplevel" => self.toplevel("fuzz").map(|t| t.2),
            "wl_pointer" | "wl_keyboard" | "wl_touch" => {
                let seat = self.global("wl_seat")?;
                let what = format!("get_{}", &iface[3..]);
                rq!(self, seat, &what, vec![Val::N(0)])
            }
            "wl_data_source" => {
                let m = self.global("wl_data_device_manager")?;
                rq!(self, m, "create_data_source", vec![Val::N(0)])
            }
            _ => {
                if self.globals.iter().any(|g| g.1 == iface) {
                    self.global(iface)
                } else {
                    None
                }
            }
        }
    }

    fn array_for(&mut self, name: &str) -> Vec<u8> {
        let n = *self.rng.pick(&[0usize, 4, 8, 16, 64, 1000]);
        let mut v: Vec<u8> = (0..n).map(|_| self.rng.u32() as u8).collect();
        if name == "states" || self.rng.chance(0.5) {
            v.truncate(v.len() / 4 * 4);
        }
        v
    }

    /// An fd for an argument: shm-like memfds of several sizes (kept, so
    /// they can be shrunk later), pipes, sockets, eventfds, /dev/null.
    pub fn fd_for(&mut self, name: &str) -> OwnedFd {
        let kind = match name {
            "fd" if self.rng.chance(0.6) => 0,
            "listen_fd" if self.rng.chance(0.5) => 5,
            _ => self.rng.below(7),
        };
        match kind {
            0 | 6 => {
                let size = *self.rng.pick(&[0u64, 1, 4096, 65536, 1 << 20, 4 << 20]);
                self.memfd(size)
            }
            1 => {
                let (r, w) = rustix::pipe::pipe().expect("pipe");
                let _ = rustix::io::write(&w, b"fuzz");
                if self.rng.chance(0.5) {
                    self.kept.push(w);
                    r
                } else {
                    self.kept.push(r);
                    w
                }
            }
            2 => {
                let (a, b) = std::os::unix::net::UnixStream::pair().expect("socketpair");
                let _ = std::io::Write::write_all(&mut &b, b"fuzz");
                self.kept.push(b.into());
                a.into()
            }
            3 => rustix::event::eventfd(1, rustix::event::EventfdFlags::CLOEXEC).expect("eventfd"),
            4 => std::fs::File::open("/dev/null").expect("/dev/null").into(),
            _ => {
                // A real listening socket (security contexts).
                let path =
                    self.runtime_dir
                        .join(format!("fuzz-listen-{}-{}", self.label, self.rng.u32()));
                let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
                let _ = std::fs::remove_file(&path);
                listener.into()
            }
        }
    }

    /// A memfd of `size` bytes with a pattern, remembered for shrinking.
    pub fn memfd(&mut self, size: u64) -> OwnedFd {
        let fd = rustix::fs::memfd_create(self.memfd_name, rustix::fs::MemfdFlags::CLOEXEC)
            .expect("memfd_create");
        rustix::fs::ftruncate(&fd, size).expect("ftruncate");
        if size > 0 && size <= 1 << 22 {
            let pattern: Vec<u8> = (0..size.min(4096)).map(|i| (i * 37) as u8).collect();
            let _ = rustix::io::pwrite(&fd, &pattern, 0);
        }
        let copy = fd.try_clone().expect("dup");
        self.memfds.push((copy, size));
        fd
    }

    fn destroy_something(&mut self) {
        let ids: Vec<u32> = self
            .objects
            .iter()
            .filter(|(id, o)| **id != 1 && o.alive && o.iface.requests.iter().any(|m| m.destructor))
            .map(|(id, _)| *id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let id = *self.rng.pick(&ids);
        let iface = self.objects[&id].iface;
        let (opcode, msg) = iface
            .requests
            .iter()
            .enumerate()
            .find(|(_, m)| m.destructor)
            .unwrap();
        let args = self.args_for(iface, msg, Mix::default());
        self.send_opcode(id, opcode as u16, args);
    }

    /// A positioner for a menu of `w`x`h` at (`x`, `y`) of its parent,
    /// with the generator's constraint adjustment.
    fn menu_positioner(&mut self, w: i32, h: i32, x: i32, y: i32) -> Option<u32> {
        let wm_base = self.global("xdg_wm_base")?;
        let p = self.req(wm_base, "create_positioner", vec![Val::N(0)])?;
        self.req(p, "set_size", vec![Val::I(w), Val::I(h)]);
        self.req(
            p,
            "set_anchor_rect",
            vec![Val::I(x), Val::I(y), Val::I(1), Val::I(1)],
        );
        let adjust = self.rng.range(0, 64) as u32;
        self.req(p, "set_constraint_adjustment", vec![Val::U(adjust)]);
        Some(p)
    }

    /// A popup (surface, xdg_surface, xdg_popup) of `parent` (0: none
    /// yet), grabbing with the latest serial sometimes.
    fn chain_popup(&mut self, parent: u32, grab: bool) -> Option<(u32, u32, u32)> {
        let wm_base = self.global("xdg_wm_base")?;
        let (w, h) = (
            *self.rng.pick(&[1, 120, 160]),
            *self.rng.pick(&[1, 80, 120]),
        );
        let (x, y) = (
            self.rng.range(-20, 200) as i32,
            self.rng.range(-20, 60) as i32,
        );
        let p = self.menu_positioner(w, h, x, y)?;
        let surface = self.surface()?;
        let xdg = self.req(wm_base, "get_xdg_surface", vec![Val::N(0), Val::O(surface)])?;
        let popup = self.req(xdg, "get_popup", vec![Val::N(0), Val::O(parent), Val::O(p)])?;
        if grab {
            let serial = self.serials.back().copied().unwrap_or(0);
            let seat = self.global("wl_seat").unwrap_or(0);
            self.req(popup, "grab", vec![Val::O(seat), Val::U(serial)]);
        }
        Some((surface, xdg, popup))
    }

    /// A chain of popups on a layer surface, as a panel's menu and its
    /// submenus: the menu made without a parent and handed over with
    /// `get_popup` (sometimes never, sometimes twice), a submenu made on it
    /// before that, between that and the menu's first commit, or after;
    /// sometimes a third level; grabs; then the chain taken down children
    /// first, parents first, with the layer surface, or not at all.
    fn layer_popup_chain(&mut self, r: u32) {
        let Some(shell) = self.global("zwlr_layer_shell_v1") else {
            return;
        };
        let layer = match self.any_live("zwlr_layer_surface_v1") {
            Some(l) if r.is_multiple_of(2) => l,
            _ => {
                let Some(surface) = self.surface() else {
                    return;
                };
                let Some(ls) = self.req(
                    shell,
                    "get_layer_surface",
                    vec![
                        Val::N(0),
                        Val::O(surface),
                        Val::O(0),
                        Val::U(2),
                        Val::S(Some(b"fuzz-panel".to_vec())),
                    ],
                ) else {
                    return;
                };
                self.req(ls, "set_size", vec![Val::U(300), Val::U(40)]);
                self.req(ls, "set_anchor", vec![Val::U(1)]);
                self.req(surface, "commit", vec![]);
                ls
            }
        };
        let order = (r / 2) % 4;
        let grabs = r.is_multiple_of(3);
        let Some((menu, menu_xdg, menu_popup)) = self.chain_popup(0, false) else {
            return;
        };
        let mut chain = vec![(menu, menu_xdg, menu_popup)];
        if order == 0 {
            chain.extend(self.chain_popup(menu_xdg, false));
        }
        if order != 3 {
            self.req(layer, "get_popup", vec![Val::O(menu_popup)]);
        }
        if r.is_multiple_of(7) {
            self.req(layer, "get_popup", vec![Val::O(menu_popup)]);
        }
        if grabs {
            let serial = self.serials.back().copied().unwrap_or(0);
            let seat = self.global("wl_seat").unwrap_or(0);
            self.req(menu_popup, "grab", vec![Val::O(seat), Val::U(serial)]);
        }
        if order == 1 {
            chain.extend(self.chain_popup(menu_xdg, grabs));
        }
        self.req(menu, "commit", vec![]);
        if order >= 2 {
            chain.extend(self.chain_popup(menu_xdg, grabs));
        }
        if r.is_multiple_of(5)
            && let Some(&(_, child_xdg, _)) = chain.get(1)
        {
            chain.extend(self.chain_popup(child_xdg, grabs));
        }
        for &(surface, _, _) in &chain[1..] {
            self.req(surface, "commit", vec![]);
        }
        match (r / 8) % 4 {
            0 => {
                for &(surface, xdg, popup) in chain.iter().rev() {
                    self.req(popup, "destroy", vec![]);
                    self.req(xdg, "destroy", vec![]);
                    self.req(surface, "destroy", vec![]);
                }
            }
            1 => {
                let (_, _, popup) = chain[0];
                self.req(popup, "destroy", vec![]);
            }
            2 => {
                self.req(layer, "destroy", vec![]);
            }
            _ => {}
        }
    }

    /// What a well-behaved client does next: acks configures with the
    /// right serial and commits a buffer of the configured size.
    pub fn autopilot(&mut self) {
        let pending: Vec<u32> = self
            .objects
            .iter()
            .filter(|(_, o)| o.alive && o.info.configure.is_some())
            .map(|(id, _)| *id)
            .collect();
        if pending.is_empty() {
            return;
        }
        let id = *self.rng.pick(&pending);
        let obj = self.objects[&id].clone();
        let serial = obj.info.configure.unwrap();
        self.info_mut(id).configure = None;
        let (surface, size) = match obj.iface.name {
            "xdg_surface" => {
                let size = self
                    .objects
                    .iter()
                    .find(|(_, o)| o.info.creator == id && o.info.size.is_some())
                    .and_then(|(_, o)| o.info.size);
                (obj.info.refs.first().copied(), size)
            }
            "zwlr_layer_surface_v1" => (obj.info.refs.first().copied(), obj.info.size),
            "ext_session_lock_surface_v1" => (obj.info.refs.first().copied(), obj.info.size),
            _ => (None, None),
        };
        self.req(id, "ack_configure", vec![Val::U(serial)]);
        let Some(surface) = surface.filter(|s| self.alive(*s)) else {
            return;
        };
        let (w, h) = match size {
            Some((w, h)) if w > 0 && h > 0 => (w.min(1024), h.min(1024)),
            _ => (
                *self.rng.pick(&[64, 120, 200, 300]),
                *self.rng.pick(&[48, 100, 160]),
            ),
        };
        if let Some(buffer) = self.shm_buffer(w, h, 0) {
            self.req(
                surface,
                "attach",
                vec![Val::O(buffer), Val::I(0), Val::I(0)],
            );
            self.req(
                surface,
                "damage_buffer",
                vec![Val::I(0), Val::I(0), Val::I(w), Val::I(h)],
            );
        }
        if self.rng.chance(0.5) {
            self.req(surface, "frame", vec![Val::N(0)]);
        }
        self.req(surface, "commit", vec![]);
    }

    /// An shm buffer of `w`x`h` (format 0 = ARGB8888, 1 = XRGB8888), its
    /// pool destroyed at once half the time.
    pub fn shm_buffer(&mut self, w: i32, h: i32, format: u32) -> Option<u32> {
        let shm = self.global("wl_shm")?;
        let stride = w.max(1) * 4;
        let size = (stride as i64 * h.max(1) as i64) as u64;
        let fd = self.memfd(size);
        let pool = self.req(
            shm,
            "create_pool",
            vec![Val::N(0), Val::H(fd), Val::I(size as i32)],
        )?;
        let buffer = self.req(
            pool,
            "create_buffer",
            vec![
                Val::N(0),
                Val::I(0),
                Val::I(w),
                Val::I(h),
                Val::I(stride),
                Val::U(format),
            ],
        );
        if self.rng.chance(0.5) {
            self.req(pool, "destroy", vec![]);
        }
        buffer
    }

    pub fn surface(&mut self) -> Option<u32> {
        let compositor = self.global("wl_compositor")?;
        self.req(compositor, "create_surface", vec![Val::N(0)])
    }

    /// An xdg toplevel (committed, waiting for its configure).
    pub fn toplevel(&mut self, app_id: &str) -> Option<(u32, u32, u32)> {
        let wm_base = self.global("xdg_wm_base")?;
        let surface = self.surface()?;
        let xdg = self.req(wm_base, "get_xdg_surface", vec![Val::N(0), Val::O(surface)])?;
        let toplevel = self.req(xdg, "get_toplevel", vec![Val::N(0)])?;
        self.req(
            toplevel,
            "set_app_id",
            vec![Val::S(Some(app_id.as_bytes().to_vec()))],
        );
        self.req(surface, "commit", vec![]);
        Some((surface, xdg, toplevel))
    }

    /// Binds every global (the first motif of every client).
    pub fn bind_all(&mut self) {
        let globals: Vec<String> = self.globals.iter().map(|g| g.1.clone()).collect();
        for g in globals {
            if self.live(&g).is_empty() {
                self.bind(&g);
            }
        }
    }

    /// Gamma control (night light): a control of a random output (a live
    /// one or a new one, which may fail: one per output), then a table of
    /// the right size (the headless software path's), short, long, empty,
    /// huge, in a pipe whose writer stays open (a blocking read would hang
    /// the compositor), in a pipe whose writer is closed, or shrunk after
    /// it was sent; sometimes destroyed after.
    pub fn gamma_motif(&mut self, r: u32) {
        let Some(manager) = self.global("zwlr_gamma_control_manager_v1") else {
            return;
        };
        let Some(output) = self
            .any_live("wl_output")
            .or_else(|| self.global("wl_output"))
        else {
            return;
        };
        let control = match self.any_live("zwlr_gamma_control_v1") {
            Some(c) if r.is_multiple_of(2) => Some(c),
            _ => rq!(
                self,
                manager,
                "get_gamma_control",
                vec![Val::N(0), Val::O(output)]
            ),
        };
        let Some(control) = control else {
            return;
        };
        let right = u64::from(limen::backend::headless::SOFTWARE_GAMMA_SIZE) * 6;
        let fd = match self.rng.below(8) {
            0 | 1 => self.memfd(right),
            2 => self.memfd(right - 2),
            3 => self.memfd(right + 2),
            4 => self.memfd(0),
            5 => self.memfd(1 << 30),
            6 => {
                let (r, w) = rustix::pipe::pipe().expect("pipe");
                let _ = rustix::io::write(&w, &[7u8; 64]);
                if self.rng.chance(0.5) {
                    self.kept.push(w);
                }
                r
            }
            _ => {
                let fd = self.memfd(right);
                let copy = fd.try_clone().expect("dup");
                rq!(self, control, "set_gamma", vec![Val::H(fd)]);
                let _ = rustix::fs::ftruncate(&copy, right / 2);
                return;
            }
        };
        rq!(self, control, "set_gamma", vec![Val::H(fd)]);
        if r.is_multiple_of(5) {
            rq!(self, control, "destroy", vec![]);
        }
    }

    /// A motif: a short sequence building state worth fuzzing.
    pub fn motif(&mut self, mix: Mix) {
        let n = self.rng.below(MOTIFS);
        self.note(format!("{} -- motif {n}", self.label));
        self.run_motif(n, mix);
    }
}

pub const MOTIFS: usize = 32;

impl Fuzzer {
    pub fn run_motif(&mut self, n: usize, mix: Mix) {
        let r = self.rng.u32();
        match n {
            0 => self.bind_all(),
            1 => {
                self.toplevel(if r.is_multiple_of(2) {
                    "fuzz"
                } else {
                    "bystander"
                });
            }
            2 => {
                // A buffer attached, then destroyed, then committed.
                let Some(surface) = self.any_live("wl_surface") else {
                    return;
                };
                let Some(buffer) = self.shm_buffer(64, 64, r % 2) else {
                    return;
                };
                rq!(
                    self,
                    surface,
                    "attach",
                    vec![Val::O(buffer), Val::I(0), Val::I(0)]
                );
                if r.is_multiple_of(3) {
                    rq!(self, buffer, "destroy", vec![]);
                }
                rq!(self, surface, "commit", vec![]);
            }
            3 => {
                // The pool shrunk under its buffers (SIGBUS if mapped
                // without a guard), then everything that reads it.
                if self.memfds.is_empty() {
                    self.shm_buffer(128, 128, 0);
                }
                // No pool could be made (wl_shm not bound yet).
                if self.memfds.is_empty() {
                    return;
                }
                let i = self.rng.below(self.memfds.len());
                let size = *self.rng.pick(&[0u64, 1, 100, 4096]);
                let _ = rustix::fs::ftruncate(self.memfds[i].0.as_fd(), size);
                for surface in self.live("wl_surface") {
                    rq!(
                        self,
                        surface,
                        "damage_buffer",
                        vec![Val::I(0), Val::I(0), Val::I(i32::MAX), Val::I(i32::MAX)]
                    );
                    rq!(self, surface, "commit", vec![]);
                }
            }
            4 => {
                // Inconsistent shm buffers.
                let Some(shm) = self.global("wl_shm") else {
                    return;
                };
                let size = *self.rng.pick(&[4096i32, 65536, 1 << 20]);
                let fd = self.memfd(size as u64);
                let Some(pool) = rq!(
                    self,
                    shm,
                    "create_pool",
                    vec![Val::N(0), Val::H(fd), Val::I(size)]
                ) else {
                    return;
                };
                for _ in 0..4 {
                    let args = vec![
                        Val::N(0),
                        Val::I(*self.rng.pick(&[0, 4, size - 4, size, -4, i32::MAX])),
                        Val::I(*self.rng.pick(&[1, 16, 64, 1000, 0, -1, i32::MAX])),
                        Val::I(*self.rng.pick(&[1, 16, 64, 1000, 0, -1, i32::MAX])),
                        Val::I(*self.rng.pick(&[4, 64, 256, 4000, 0, -4, 3, i32::MAX])),
                        Val::U(*self.rng.pick(&[0, 1, 2, 0x3432_5241, u32::MAX])),
                    ];
                    let buffer = rq!(self, pool, "create_buffer", args);
                    if let (Some(b), Some(s)) = (buffer, self.any_live("wl_surface")) {
                        rq!(self, s, "attach", vec![Val::O(b), Val::I(0), Val::I(0)]);
                        rq!(self, s, "commit", vec![]);
                    }
                }
                if r.is_multiple_of(2) {
                    let grow = *self.rng.pick(&[size * 2, size, i32::MAX, 1]);
                    rq!(self, pool, "resize", vec![Val::I(grow)]);
                }
            }
            5 => {
                // Subsurface chains and cycles.
                let Some(sub) = self.global("wl_subcompositor") else {
                    return;
                };
                let mut chain = Vec::new();
                for _ in 0..self.rng.range(2, 5) {
                    if let Some(s) = self.surface() {
                        chain.push(s);
                    }
                }
                if let Some(s) = self.any_live("wl_surface") {
                    chain.insert(0, s);
                }
                for w in chain.windows(2) {
                    let ss = rq!(
                        self,
                        sub,
                        "get_subsurface",
                        vec![Val::N(0), Val::O(w[1]), Val::O(w[0])]
                    );
                    if let Some(ss) = ss {
                        rq!(
                            self,
                            ss,
                            "set_position",
                            vec![Val::I(self.rng.range(-300, 300) as i32), Val::I(10)]
                        );
                        if r.is_multiple_of(2) {
                            rq!(self, ss, "set_desync", vec![]);
                        }
                    }
                }
                if r.is_multiple_of(4) && chain.len() > 2 {
                    // Close the loop.
                    rq!(
                        self,
                        sub,
                        "get_subsurface",
                        vec![Val::N(0), Val::O(chain[0]), Val::O(*chain.last().unwrap())]
                    );
                }
                for s in chain.iter().rev() {
                    if let Some(b) = self.shm_buffer(32, 32, 1) {
                        rq!(self, *s, "attach", vec![Val::O(b), Val::I(0), Val::I(0)]);
                    }
                    rq!(self, *s, "commit", vec![]);
                }
            }
            6 => {
                // A popup of a toplevel (or of nothing), positioner from
                // the generator.
                let Some(wm_base) = self.global("xdg_wm_base") else {
                    return;
                };
                let Some(pos) = rq!(self, wm_base, "create_positioner", vec![Val::N(0)]) else {
                    return;
                };
                let w = *self.rng.pick(&[0, 1, 50, 200, i32::MAX]);
                rq!(
                    self,
                    pos,
                    "set_size",
                    vec![Val::I(w), Val::I(*self.rng.pick(&[0, 1, 40, 100]))]
                );
                rq!(
                    self,
                    pos,
                    "set_anchor_rect",
                    vec![
                        Val::I(self.rng.range(-100, 300) as i32),
                        Val::I(self.rng.range(-100, 300) as i32),
                        Val::I(*self.rng.pick(&[0, 1, 10, -1, i32::MAX])),
                        Val::I(*self.rng.pick(&[0, 1, 10, -1])),
                    ]
                );
                for name in [
                    "set_anchor",
                    "set_gravity",
                    "set_constraint_adjustment",
                    "set_offset",
                    "set_reactive",
                    "set_parent_size",
                ] {
                    if self.rng.chance(0.6) {
                        let obj = self.objects[&pos].clone();
                        let (op, msg) = obj.iface.request(name).unwrap();
                        let args = self.args_for(obj.iface, msg, mix);
                        self.send_opcode(pos, op, args);
                    }
                }
                let Some(surface) = self.surface() else {
                    return;
                };
                let Some(xdg) = rq!(
                    self,
                    wm_base,
                    "get_xdg_surface",
                    vec![Val::N(0), Val::O(surface)]
                ) else {
                    return;
                };
                let parents = self.live("xdg_surface");
                let parent = if r.is_multiple_of(5) || parents.is_empty() {
                    0
                } else {
                    *self.rng.pick(&parents)
                };
                let popup = rq!(
                    self,
                    xdg,
                    "get_popup",
                    vec![Val::N(0), Val::O(parent), Val::O(pos)]
                );
                if let (Some(popup), true) = (popup, r.is_multiple_of(3)) {
                    let serial = self.serials.back().copied().unwrap_or(0);
                    let seat = self.global("wl_seat").unwrap_or(0);
                    rq!(self, popup, "grab", vec![Val::O(seat), Val::U(serial)]);
                }
                rq!(self, surface, "commit", vec![]);
            }
            7 => {
                // A layer surface with generated anchors, size, zone.
                let Some(shell) = self.global("zwlr_layer_shell_v1") else {
                    return;
                };
                let Some(surface) = self.surface() else {
                    return;
                };
                let output = if r.is_multiple_of(3) {
                    0
                } else {
                    self.global("wl_output").unwrap_or(0)
                };
                let layer = r % 5;
                let Some(ls) = rq!(
                    self,
                    shell,
                    "get_layer_surface",
                    vec![
                        Val::N(0),
                        Val::O(surface),
                        Val::O(output),
                        Val::U(layer),
                        Val::S(Some(b"fuzz".to_vec())),
                    ]
                ) else {
                    return;
                };
                rq!(
                    self,
                    ls,
                    "set_anchor",
                    vec![Val::U(self.rng.range(0, 16) as u32)]
                );
                rq!(
                    self,
                    ls,
                    "set_size",
                    vec![
                        Val::U(*self.rng.pick(&[0, 0, 1, 100, 5000, u32::MAX])),
                        Val::U(*self.rng.pick(&[0, 0, 1, 30, 5000, u32::MAX])),
                    ]
                );
                rq!(
                    self,
                    ls,
                    "set_exclusive_zone",
                    vec![Val::I(*self.rng.pick(&[
                        0,
                        -1,
                        30,
                        10_000,
                        i32::MAX,
                        i32::MIN
                    ]))]
                );
                rq!(
                    self,
                    ls,
                    "set_margin",
                    vec![
                        Val::I(*self.rng.pick(&[0, 10, -10, i32::MAX, i32::MIN])),
                        Val::I(*self.rng.pick(&[0, 10, i32::MAX])),
                        Val::I(*self.rng.pick(&[0, 10, i32::MIN])),
                        Val::I(*self.rng.pick(&[0, 10, -1000])),
                    ]
                );
                if r.is_multiple_of(2) {
                    rq!(
                        self,
                        ls,
                        "set_keyboard_interactivity",
                        vec![Val::U(self.rng.range(0, 3) as u32)]
                    );
                }
                rq!(self, surface, "commit", vec![]);
            }
            8 => {
                // Regions with many rectangles, as input and opaque regions.
                let Some(c) = self.global("wl_compositor") else {
                    return;
                };
                let Some(region) = rq!(self, c, "create_region", vec![Val::N(0)]) else {
                    return;
                };
                let n = *self.rng.pick(&[10, 100, 500]);
                for i in 0..n {
                    let op = if i % 3 == 2 { "subtract" } else { "add" };
                    let v = |s: &mut Self| s.rng.range(-2000, 2000) as i32;
                    let (x, y, w, h) = (v(self), v(self), v(self), v(self));
                    rq!(
                        self,
                        region,
                        op,
                        vec![Val::I(x), Val::I(y), Val::I(w), Val::I(h)]
                    );
                }
                if let Some(s) = self.any_live("wl_surface") {
                    let what = if r.is_multiple_of(2) {
                        "set_input_region"
                    } else {
                        "set_opaque_region"
                    };
                    rq!(self, s, what, vec![Val::O(region)]);
                    rq!(self, s, "commit", vec![]);
                }
            }
            9 => {
                // Viewports: source outside the buffer, zero and negative
                // destinations, scale and transform extremes.
                let Some(vp) = self.global("wp_viewporter") else {
                    return;
                };
                let Some(s) = self.any_live("wl_surface") else {
                    return;
                };
                let v = rq!(self, vp, "get_viewport", vec![Val::N(0), Val::O(s)]);
                if let Some(v) = v {
                    let f = |s: &mut Self| {
                        *s.rng
                            .pick(&[-256, 0, 256, 2560, 1 << 24, i32::MAX, i32::MIN, -1])
                    };
                    let args = vec![
                        Val::F(f(self)),
                        Val::F(f(self)),
                        Val::F(f(self)),
                        Val::F(f(self)),
                    ];
                    rq!(self, v, "set_source", args);
                    let d = |s: &mut Self| *s.rng.pick(&[-1, 0, 1, 100, i32::MAX]);
                    let args = vec![Val::I(d(self)), Val::I(d(self))];
                    rq!(self, v, "set_destination", args);
                }
                rq!(
                    self,
                    s,
                    "set_buffer_scale",
                    vec![Val::I(*self.rng.pick(&[0, 1, 2, -1, i32::MAX]))]
                );
                rq!(
                    self,
                    s,
                    "set_buffer_transform",
                    vec![Val::I(self.rng.range(-1, 9) as i32)]
                );
                rq!(self, s, "commit", vec![]);
            }
            10 => {
                // A capture session of the output or a toplevel with a
                // buffer that fits (or not), and its frame.
                let Some(mgr) = self.global("ext_image_copy_capture_manager_v1") else {
                    return;
                };
                let source = if r.is_multiple_of(2) {
                    let Some(m) = self.global("ext_output_image_capture_source_manager_v1") else {
                        return;
                    };
                    let Some(out) = self.global("wl_output") else {
                        return;
                    };
                    rq!(self, m, "create_source", vec![Val::N(0), Val::O(out)])
                } else {
                    let Some(m) =
                        self.global("ext_foreign_toplevel_image_capture_source_manager_v1")
                    else {
                        return;
                    };
                    let Some(h) = self.any_live("ext_foreign_toplevel_handle_v1") else {
                        self.global("ext_foreign_toplevel_list_v1");
                        return;
                    };
                    rq!(self, m, "create_source", vec![Val::N(0), Val::O(h)])
                };
                let Some(source) = source else { return };
                let opts = self.rng.range(0, 1) as u32;
                rq!(
                    self,
                    mgr,
                    "create_session",
                    vec![Val::N(0), Val::O(source), Val::U(opts)]
                );
            }
            11 => {
                // A frame of a session that has its constraints.
                let ready: Vec<u32> = self
                    .live("ext_image_copy_capture_session_v1")
                    .into_iter()
                    .filter(|s| self.info(*s).ready)
                    .collect();
                if ready.is_empty() {
                    return;
                }
                let session = *self.rng.pick(&ready);
                let info = self.info(session);
                let (w, h) = info.size.unwrap_or((64, 64));
                let (w, h) = if r.is_multiple_of(4) {
                    (w + 1, h)
                } else {
                    (w, h)
                };
                let Some(frame) = rq!(self, session, "create_frame", vec![Val::N(0)]) else {
                    return;
                };
                let format = if info.format == Some(1) { 1 } else { 0 };
                if !r.is_multiple_of(7)
                    && let Some(b) = self.shm_buffer(w, h, format)
                {
                    rq!(self, frame, "attach_buffer", vec![Val::O(b)]);
                    if r.is_multiple_of(5) {
                        // Swapped under the frame.
                        rq!(self, b, "destroy", vec![]);
                    }
                }
                rq!(
                    self,
                    frame,
                    "damage_buffer",
                    vec![Val::I(0), Val::I(0), Val::I(w), Val::I(h)]
                );
                rq!(self, frame, "capture", vec![]);
                if r.is_multiple_of(6) {
                    rq!(self, frame, "capture", vec![]);
                }
            }
            12 => {
                // wlr-screencopy: a frame and a copy into a fitting buffer.
                let Some(mgr) = self.global("zwlr_screencopy_manager_v1") else {
                    return;
                };
                let Some(out) = self.global("wl_output") else {
                    return;
                };
                let frame = if r.is_multiple_of(2) {
                    rq!(
                        self,
                        mgr,
                        "capture_output",
                        vec![Val::N(0), Val::I((r % 2) as i32), Val::O(out)]
                    )
                } else {
                    let i = |s: &mut Self| *s.rng.pick(&[0, 10, -10, 100, i32::MAX, i32::MIN]);
                    let args = vec![
                        Val::N(0),
                        Val::I(1),
                        Val::O(out),
                        Val::I(i(self)),
                        Val::I(i(self)),
                        Val::I(i(self)),
                        Val::I(i(self)),
                    ];
                    rq!(self, mgr, "capture_output_region", args)
                };
                let _ = frame;
            }
            13 => {
                // A screencopy frame with its constraints: copy.
                let ready: Vec<u32> = self
                    .live("zwlr_screencopy_frame_v1")
                    .into_iter()
                    .filter(|f| self.info(*f).size.is_some())
                    .collect();
                if ready.is_empty() {
                    return;
                }
                let frame = *self.rng.pick(&ready);
                let (w, h) = self.info(frame).size.unwrap();
                let (w, h) = if r.is_multiple_of(5) {
                    (w, h + 3)
                } else {
                    (w, h)
                };
                if let Some(b) = self.shm_buffer(w.max(1), h.max(1), 1) {
                    let what = if r.is_multiple_of(2) {
                        "copy"
                    } else {
                        "copy_with_damage"
                    };
                    rq!(self, frame, what, vec![Val::O(b)]);
                    if r.is_multiple_of(3) {
                        rq!(self, b, "destroy", vec![]);
                    }
                }
            }
            14 => {
                // The session lock, with lock surfaces for any output and
                // surface.
                let Some(mgr) = self.global("ext_session_lock_manager_v1") else {
                    return;
                };
                let lock = match self.any_live("ext_session_lock_v1") {
                    Some(l) if !r.is_multiple_of(3) => l,
                    _ => match rq!(self, mgr, "lock", vec![Val::N(0)]) {
                        Some(l) => l,
                        None => return,
                    },
                };
                let Some(s) = self.surface() else { return };
                let out = self.global("wl_output").unwrap_or(0);
                rq!(
                    self,
                    lock,
                    "get_lock_surface",
                    vec![Val::N(0), Val::O(s), Val::O(out)]
                );
                rq!(self, s, "commit", vec![]);
                if r.is_multiple_of(4) {
                    rq!(self, lock, "unlock_and_destroy", vec![]);
                }
            }
            15 => {
                // Selections: sources with offers, set with any serial,
                // drags with an icon.
                let Some(mgr) = self.global("wl_data_device_manager") else {
                    return;
                };
                let Some(seat) = self.global("wl_seat") else {
                    return;
                };
                let device = match self.any_live("wl_data_device") {
                    Some(d) => d,
                    None => {
                        match rq!(self, mgr, "get_data_device", vec![Val::N(0), Val::O(seat)]) {
                            Some(d) => d,
                            None => return,
                        }
                    }
                };
                let Some(src) = rq!(self, mgr, "create_data_source", vec![Val::N(0)]) else {
                    return;
                };
                for _ in 0..self.rng.range(0, 4) {
                    let mime = self.string_for(
                        &Arg {
                            name: "mime_type",
                            ty: Ty::Str,
                            iface: None,
                            nullable: false,
                            enum_ref: None,
                        },
                        false,
                        mix,
                    );
                    rq!(self, src, "offer", vec![mime]);
                }
                let serial = self.serials.back().copied().unwrap_or(r);
                if r.is_multiple_of(2) {
                    rq!(
                        self,
                        device,
                        "set_selection",
                        vec![Val::O(src), Val::U(serial)]
                    );
                } else {
                    rq!(
                        self,
                        src,
                        "set_actions",
                        vec![Val::U(self.rng.range(0, 7) as u32)]
                    );
                    let origin = self.any_live("wl_surface").unwrap_or(0);
                    let icon = if r.is_multiple_of(3) {
                        self.surface().unwrap_or(0)
                    } else {
                        0
                    };
                    rq!(
                        self,
                        device,
                        "start_drag",
                        vec![Val::O(src), Val::O(origin), Val::O(icon), Val::U(serial)]
                    );
                    if icon != 0
                        && let Some(b) = self.shm_buffer(16, 16, 0)
                    {
                        rq!(
                            self,
                            icon,
                            "attach",
                            vec![Val::O(b), Val::I(-5), Val::I(-5)]
                        );
                        rq!(self, icon, "commit", vec![]);
                    }
                    if r.is_multiple_of(5) {
                        rq!(self, src, "destroy", vec![]);
                    }
                }
            }
            16 => {
                // Data control and primary selection sources.
                let (mgr_name, dev_req) = *self.rng.pick(&[
                    ("zwlr_data_control_manager_v1", "get_data_device"),
                    ("ext_data_control_manager_v1", "get_data_device"),
                    ("zwp_primary_selection_device_manager_v1", "get_device"),
                ]);
                let Some(mgr) = self.global(mgr_name) else {
                    return;
                };
                let Some(seat) = self.global("wl_seat") else {
                    return;
                };
                let Some(device) = rq!(self, mgr, dev_req, vec![Val::N(0), Val::O(seat)]) else {
                    return;
                };
                let create = if mgr_name.starts_with("zwp") {
                    "create_source"
                } else {
                    "create_data_source"
                };
                let Some(src) = rq!(self, mgr, create, vec![Val::N(0)]) else {
                    return;
                };
                rq!(
                    self,
                    src,
                    "offer",
                    vec![Val::S(Some(b"text/plain".to_vec()))]
                );
                let serial = self.serials.back().copied().unwrap_or(0);
                if mgr_name.starts_with("zwp") {
                    rq!(
                        self,
                        device,
                        "set_selection",
                        vec![Val::O(src), Val::U(serial)]
                    );
                } else if r.is_multiple_of(2) {
                    rq!(self, device, "set_selection", vec![Val::O(src)]);
                } else {
                    rq!(self, device, "set_primary_selection", vec![Val::O(src)]);
                }
                if r.is_multiple_of(3) {
                    // Read every offer it was given.
                    for offer in self
                        .live("zwlr_data_control_offer_v1")
                        .into_iter()
                        .chain(self.live("ext_data_control_offer_v1"))
                        .chain(self.live("wl_data_offer"))
                    {
                        let (rd, w) = rustix::pipe::pipe().expect("pipe");
                        self.kept.push(rd);
                        rq!(
                            self,
                            offer,
                            "receive",
                            vec![Val::S(Some(b"text/plain".to_vec())), Val::H(w)]
                        );
                    }
                }
            }
            17 => {
                // xdg-activation: tokens made and used, also twice.
                let Some(act) = self.global("xdg_activation_v1") else {
                    return;
                };
                if r.is_multiple_of(2) {
                    let Some(tok) = rq!(self, act, "get_activation_token", vec![Val::N(0)]) else {
                        return;
                    };
                    if let Some(seat) = self.global("wl_seat") {
                        let serial = self.serials.back().copied().unwrap_or(0);
                        rq!(self, tok, "set_serial", vec![Val::U(serial), Val::O(seat)]);
                    }
                    if let Some(s) = self.any_live("wl_surface") {
                        rq!(self, tok, "set_surface", vec![Val::O(s)]);
                    }
                    rq!(self, tok, "commit", vec![]);
                } else if let Some(s) = self.any_live("wl_surface") {
                    let token = self.string_for(
                        &Arg {
                            name: "token",
                            ty: Ty::Str,
                            iface: None,
                            nullable: false,
                            enum_ref: None,
                        },
                        false,
                        mix,
                    );
                    rq!(self, act, "activate", vec![token, Val::O(s)]);
                }
            }
            18 => {
                // xdg-foreign: export, import, parents across them.
                let Some(exp) = self.global("zxdg_exporter_v2") else {
                    return;
                };
                let Some(imp) = self.global("zxdg_importer_v2") else {
                    return;
                };
                if let Some(s) = self.any_live("wl_surface") {
                    rq!(self, exp, "export_toplevel", vec![Val::N(0), Val::O(s)]);
                }
                let handle = self.string_for(
                    &Arg {
                        name: "handle",
                        ty: Ty::Str,
                        iface: None,
                        nullable: false,
                        enum_ref: None,
                    },
                    false,
                    mix,
                );
                if let Some(i) = rq!(self, imp, "import_toplevel", vec![Val::N(0), handle])
                    && let Some(s) = self.any_live("wl_surface")
                {
                    rq!(self, i, "set_parent_of", vec![Val::O(s)]);
                }
            }
            19 => {
                // Transient-for loops.
                let tl = self.live("xdg_toplevel");
                if tl.len() >= 2 {
                    let a = *self.rng.pick(&tl);
                    let b = *self.rng.pick(&tl);
                    rq!(self, a, "set_parent", vec![Val::O(b)]);
                    rq!(self, b, "set_parent", vec![Val::O(a)]);
                } else {
                    self.toplevel("fuzz");
                }
            }
            20 => {
                // Toplevel icons: huge, odd, many scales.
                let Some(mgr) = self.global("xdg_toplevel_icon_manager_v1") else {
                    return;
                };
                let Some(icon) = rq!(self, mgr, "create_icon", vec![Val::N(0)]) else {
                    return;
                };
                for _ in 0..self.rng.range(1, 4) {
                    let size = *self.rng.pick(&[1, 16, 64, 256, 1024, 2048]);
                    let h = if r.is_multiple_of(7) { size + 1 } else { size };
                    if let Some(b) = self.shm_buffer(size, h, 0) {
                        let scale = *self.rng.pick(&[1, 2, 0, -1, i32::MAX]);
                        rq!(self, icon, "add_buffer", vec![Val::O(b), Val::I(scale)]);
                    }
                }
                rq!(self, icon, "set_name", vec![Val::S(Some(b"fuzz".to_vec()))]);
                if let Some(t) = self.any_live("xdg_toplevel") {
                    rq!(self, mgr, "set_icon", vec![Val::O(t), Val::O(icon)]);
                    if let Some(s) = self.any_live("wl_surface") {
                        rq!(self, s, "commit", vec![]);
                    }
                }
            }
            21 => {
                // dmabuf params with plane counts, offsets, modifiers and
                // sizes from the generator (memfds: never importable).
                let Some(dmabuf) = self.global("zwp_linux_dmabuf_v1") else {
                    return;
                };
                let Some(params) = rq!(self, dmabuf, "create_params", vec![Val::N(0)]) else {
                    return;
                };
                for plane in 0..self.rng.range(0, 5) {
                    let size = *self.rng.pick(&[0, 4096, 1 << 20]);
                    let fd = self.memfd(size);
                    let idx = if r.is_multiple_of(4) {
                        plane as u32
                    } else {
                        self.rng.range(0, 5) as u32
                    };
                    let args = vec![
                        Val::H(fd),
                        Val::U(idx),
                        Val::U(*self.rng.pick(&[0, 4096, u32::MAX])),
                        Val::U(*self.rng.pick(&[0, 256, 4096, u32::MAX])),
                        Val::U(*self.rng.pick(&[0, 0x0300_0000, u32::MAX])),
                        Val::U(*self.rng.pick(&[0, 1, 0x0060_6014, u32::MAX])),
                    ];
                    rq!(self, params, "add", args);
                }
                let args = vec![
                    Val::I(*self.rng.pick(&[0, 1, 64, 16384, i32::MAX, -1])),
                    Val::I(*self.rng.pick(&[0, 1, 64, 16384, i32::MAX, -1])),
                    Val::U(*self.rng.pick(&[0x3432_5241, 0x3432_5258, 0, 0x3231_564e])),
                    Val::U(self.rng.range(0, 8) as u32),
                ];
                if r.is_multiple_of(2) {
                    rq!(self, params, "create", args);
                } else {
                    let mut a = vec![Val::N(0)];
                    a.extend(args);
                    rq!(self, params, "create_immed", a);
                }
            }
            22 => {
                // Explicit sync with timelines that are no syncobjs.
                let Some(mgr) = self.global("wp_linux_drm_syncobj_manager_v1") else {
                    return;
                };
                let Some(s) = self.any_live("wl_surface") else {
                    return;
                };
                let surf = rq!(self, mgr, "get_surface", vec![Val::N(0), Val::O(s)]);
                let fd = self.fd_for("fd");
                let tl = rq!(self, mgr, "import_timeline", vec![Val::N(0), Val::H(fd)]);
                if let (Some(surf), Some(tl)) = (surf, tl) {
                    let p = |s: &mut Self| *s.rng.pick(&[0u32, 1, u32::MAX]);
                    let a = vec![Val::O(tl), Val::U(p(self)), Val::U(p(self))];
                    rq!(self, surf, "set_acquire_point", a);
                    let a = vec![Val::O(tl), Val::U(p(self)), Val::U(p(self))];
                    rq!(self, surf, "set_release_point", a);
                    rq!(self, s, "commit", vec![]);
                }
            }
            23 => {
                // Text input and input method out of order.
                if let Some(mgr) = self.global("zwp_text_input_manager_v3")
                    && let Some(seat) = self.global("wl_seat")
                {
                    let ti = match self.any_live("zwp_text_input_v3") {
                        Some(t) => Some(t),
                        None => rq!(self, mgr, "get_text_input", vec![Val::N(0), Val::O(seat)]),
                    };
                    if let Some(ti) = ti {
                        for name in [
                            "enable",
                            "set_surrounding_text",
                            "set_cursor_rectangle",
                            "commit",
                            "disable",
                            "commit",
                        ] {
                            if self.rng.chance(0.6) {
                                let obj = self.objects[&ti].clone();
                                let (op, msg) = obj.iface.request(name).unwrap();
                                let args = self.args_for(obj.iface, msg, mix);
                                self.send_opcode(ti, op, args);
                            }
                        }
                    }
                }
                if let Some(mgr) = self.global("zwp_input_method_manager_v2")
                    && let Some(seat) = self.global("wl_seat")
                {
                    let im = match self.any_live("zwp_input_method_v2") {
                        Some(i) => Some(i),
                        None => rq!(self, mgr, "get_input_method", vec![Val::O(seat), Val::N(0)]),
                    };
                    if let Some(im) = im {
                        rq!(
                            self,
                            im,
                            "commit_string",
                            vec![Val::S(Some(b"fuzz".to_vec()))]
                        );
                        rq!(
                            self,
                            im,
                            "set_preedit_string",
                            vec![Val::S(Some(b"pre".to_vec())), Val::I(-1), Val::I(i32::MAX)]
                        );
                        rq!(
                            self,
                            im,
                            "delete_surrounding_text",
                            vec![Val::U(u32::MAX), Val::U(u32::MAX)]
                        );
                        let serial = self.rng.u32() % 4;
                        rq!(self, im, "commit", vec![Val::U(serial)]);
                        if r.is_multiple_of(3)
                            && let Some(s) = self.surface()
                        {
                            rq!(
                                self,
                                im,
                                "get_input_popup_surface",
                                vec![Val::N(0), Val::O(s)]
                            );
                            if let Some(b) = self.shm_buffer(50, 20, 0) {
                                rq!(self, s, "attach", vec![Val::O(b), Val::I(0), Val::I(0)]);
                            }
                            rq!(self, s, "commit", vec![]);
                        }
                        if r.is_multiple_of(4) {
                            rq!(self, im, "grab_keyboard", vec![Val::N(0)]);
                        }
                    }
                }
            }
            24 => {
                // A virtual keyboard with a keymap from the generator.
                let Some(mgr) = self.global("zwp_virtual_keyboard_manager_v1") else {
                    return;
                };
                let Some(seat) = self.global("wl_seat") else {
                    return;
                };
                let Some(kb) = rq!(
                    self,
                    mgr,
                    "create_virtual_keyboard",
                    vec![Val::O(seat), Val::N(0)]
                ) else {
                    return;
                };
                let fd = self.fd_for("fd");
                let size = *self.rng.pick(&[0u32, 1, 100, 4096, 65536, 1 << 24]);
                rq!(
                    self,
                    kb,
                    "keymap",
                    vec![Val::U(1), Val::H(fd), Val::U(size)]
                );
                rq!(self, kb, "key", vec![Val::U(0), Val::U(30), Val::U(1)]);
                rq!(self, kb, "key", vec![Val::U(0), Val::U(30), Val::U(0)]);
            }
            25 => {
                // Security contexts with listeners that are not listening
                // sockets, and a real one.
                let Some(mgr) = self.global("wp_security_context_manager_v1") else {
                    return;
                };
                let listen = self.fd_for("listen_fd");
                let close = self.fd_for("close_fd");
                let Some(ctx) = rq!(
                    self,
                    mgr,
                    "create_listener",
                    vec![Val::N(0), Val::H(listen), Val::H(close)]
                ) else {
                    return;
                };
                rq!(
                    self,
                    ctx,
                    "set_sandbox_engine",
                    vec![Val::S(Some(b"org.fuzz".to_vec()))]
                );
                if r.is_multiple_of(3) {
                    rq!(
                        self,
                        ctx,
                        "set_app_id",
                        vec![Val::S(Some(b"fuzz".to_vec()))]
                    );
                    rq!(
                        self,
                        ctx,
                        "set_app_id",
                        vec![Val::S(Some(b"again".to_vec()))]
                    );
                }
                rq!(self, ctx, "commit", vec![]);
            }
            26 => {
                // Output management: configurations of every kind.
                let Some(mgr) = self.global("zwlr_output_manager_v1") else {
                    return;
                };
                let serial = self.serials.back().copied().unwrap_or(0);
                let Some(cfg) = rq!(
                    self,
                    mgr,
                    "create_configuration",
                    vec![Val::N(0), Val::U(serial)]
                ) else {
                    return;
                };
                for head in self.live("zwlr_output_head_v1") {
                    if r.is_multiple_of(3) {
                        rq!(self, cfg, "disable_head", vec![Val::O(head)]);
                        continue;
                    }
                    let Some(ch) = rq!(self, cfg, "enable_head", vec![Val::N(0), Val::O(head)])
                    else {
                        continue;
                    };
                    let names = [
                        "set_mode",
                        "set_custom_mode",
                        "set_position",
                        "set_transform",
                        "set_scale",
                        "set_adaptive_sync",
                    ];
                    for name in names {
                        if self.rng.chance(0.4) {
                            let obj = self.objects[&ch].clone();
                            let Some((op, msg)) = obj.iface.request(name) else {
                                continue;
                            };
                            let args = self.args_for(obj.iface, msg, mix);
                            self.send_opcode(ch, op, args);
                        }
                    }
                }
                let apply = !self
                    .never
                    .contains(&("zwlr_output_configuration_v1", "apply"));
                let what = if r.is_multiple_of(2) || !apply {
                    "test"
                } else {
                    "apply"
                };
                rq!(self, cfg, what, vec![]);
            }
            27 => {
                // Materials on a surface: regions with absurd parameters.
                let Some(mgr) = self
                    .global("limen_material_manager_v1")
                    .or_else(|| self.global("ext_background_effect_manager_v1"))
                else {
                    return;
                };
                let Some(s) = self.any_live("wl_surface") else {
                    return;
                };
                if self.iface_of(mgr) == Some("limen_material_manager_v1") {
                    let Some(m) = rq!(
                        self,
                        mgr,
                        "get_surface_materials",
                        vec![Val::N(0), Val::O(s)]
                    ) else {
                        return;
                    };
                    for _ in 0..self.rng.range(1, 5) {
                        let obj = self.objects[&m].clone();
                        let Some((op, msg)) = obj.iface.request("create_region") else {
                            return;
                        };
                        let args = self.args_for(obj.iface, msg, mix);
                        let Some(region) = self.send_opcode(m, op, args) else {
                            continue;
                        };
                        let robj = self.objects[&region].clone();
                        for (i, msg) in robj.iface.requests.iter().enumerate() {
                            if !msg.destructor && self.rng.chance(0.5) {
                                let args =
                                    self.args_for(robj.iface, msg, Mix { absurd: 0.4, ..mix });
                                self.send_opcode(region, i as u16, args);
                            }
                        }
                    }
                } else {
                    let Some(e) = rq!(
                        self,
                        mgr,
                        "get_background_effect",
                        vec![Val::N(0), Val::O(s)]
                    ) else {
                        return;
                    };
                    let region = match self.global("wl_compositor") {
                        Some(c) => rq!(self, c, "create_region", vec![Val::N(0)]),
                        None => None,
                    };
                    if let Some(region) = region {
                        rq!(
                            self,
                            region,
                            "add",
                            vec![Val::I(-10), Val::I(-10), Val::I(i32::MAX), Val::I(100)]
                        );
                        rq!(self, e, "set_blur_region", vec![Val::O(region)]);
                    }
                }
                rq!(self, s, "commit", vec![]);
            }
            28 => {
                // Thousands of objects.
                let n = *self.rng.pick(&[200, 1000, 3000]);
                for _ in 0..n {
                    match r % 3 {
                        0 => {
                            self.surface();
                        }
                        1 => {
                            rq!(self, 1, "sync", vec![Val::N(0)]);
                        }
                        _ => {
                            if let Some(s) = self.any_live("wl_surface") {
                                rq!(self, s, "frame", vec![Val::N(0)]);
                            }
                        }
                    }
                }
            }
            29 => self.gamma_motif(r),
            30 => self.layer_popup_chain(r),
            _ => {
                // Pointer constraints, cursor shapes, idle, inhibitors,
                // presentation feedback, fractional scale, tearing: the
                // per-surface extras on a random surface.
                let Some(s) = self.any_live("wl_surface") else {
                    return;
                };
                let extras: &[(&str, &str)] = &[
                    ("zwp_pointer_constraints_v1", "lock_pointer"),
                    ("zwp_pointer_constraints_v1", "confine_pointer"),
                    ("wp_fractional_scale_manager_v1", "get_fractional_scale"),
                    ("wp_tearing_control_manager_v1", "get_tearing_control"),
                    ("wp_content_type_manager_v1", "get_surface_content_type"),
                    ("wp_alpha_modifier_v1", "get_surface"),
                    ("zwp_idle_inhibit_manager_v1", "create_inhibitor"),
                    ("wp_presentation", "feedback"),
                    ("xdg_wm_dialog_v1", "get_xdg_dialog"),
                    (
                        "zwp_keyboard_shortcuts_inhibit_manager_v1",
                        "inhibit_shortcuts",
                    ),
                    ("zxdg_decoration_manager_v1", "get_toplevel_decoration"),
                    ("ext_idle_notifier_v1", "get_idle_notification"),
                    ("wp_cursor_shape_manager_v1", "get_pointer"),
                    ("zwp_relative_pointer_manager_v1", "get_relative_pointer"),
                    ("zwp_pointer_gestures_v1", "get_swipe_gesture"),
                    ("xdg_system_bell_v1", "ring"),
                    ("ext_foreign_toplevel_list_v1", "stop"),
                ];
                let (global, request) = *self.rng.pick(extras);
                let Some(g) = self.global(global) else { return };
                let obj = self.objects[&g].clone();
                let Some((op, msg)) = obj.iface.request(request) else {
                    return;
                };
                let mut args = self.args_for(obj.iface, msg, mix);
                // The surface argument: the chosen one.
                for (a, v) in msg.args.iter().zip(args.iter_mut()) {
                    if a.iface == Some("wl_surface") {
                        *v = Val::O(s);
                    }
                }
                self.send_opcode(g, op, args);
                rq!(self, s, "commit", vec![]);
            }
        }
    }
}
