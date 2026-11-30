//! The protocols limen serves, read from `protocols.txt` (made from the
//! protocol XML): interfaces with their requests, events and enums, with
//! argument names, so that the fuzzer can encode requests, decode events,
//! give arguments values that suit their names and check that a protocol
//! error is one the interface defines.

use std::{collections::HashMap, sync::OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    Int,
    Uint,
    Fixed,
    Str,
    Obj,
    New,
    Arr,
    Fd,
}

#[derive(Debug, Clone)]
pub struct Arg {
    pub name: &'static str,
    pub ty: Ty,
    /// The interface of an object or new_id argument, if the XML names one.
    pub iface: Option<&'static str>,
    pub nullable: bool,
    /// `enum` attribute: `name` (this interface) or `interface.name`.
    pub enum_ref: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub struct Msg {
    pub name: &'static str,
    pub since: u32,
    pub destructor: bool,
    pub args: Vec<Arg>,
}

impl Msg {
    /// The interface this message creates, if it has a typed new_id.
    pub fn child(&self) -> Option<&'static str> {
        self.args
            .iter()
            .find(|a| a.ty == Ty::New)
            .and_then(|a| a.iface)
    }

    /// Whether a new_id argument has no interface (`wl_registry.bind`):
    /// on the wire it is a string, a version and the id.
    pub fn untyped_new_id(&self) -> bool {
        self.args
            .iter()
            .any(|a| a.ty == Ty::New && a.iface.is_none())
    }
}

#[derive(Debug, Clone)]
pub struct Enum {
    pub name: &'static str,
    pub bitfield: bool,
    pub entries: Vec<(u32, &'static str)>,
}

#[derive(Debug, Clone)]
pub struct Iface {
    pub name: &'static str,
    pub version: u32,
    pub protocol: &'static str,
    pub requests: Vec<Msg>,
    pub events: Vec<Msg>,
    pub enums: Vec<Enum>,
}

impl Iface {
    pub fn request(&self, name: &str) -> Option<(u16, &Msg)> {
        self.requests
            .iter()
            .enumerate()
            .find(|(_, m)| m.name == name)
            .map(|(i, m)| (i as u16, m))
    }

    pub fn enum_named(&self, name: &str) -> Option<&Enum> {
        self.enums.iter().find(|e| e.name == name)
    }

    /// Whether `code` is an entry of the interface's `error` enum.
    pub fn defines_error(&self, code: u32) -> bool {
        self.enum_named("error")
            .is_some_and(|e| e.entries.iter().any(|(v, _)| *v == code))
    }

    pub fn error_name(&self, code: u32) -> Option<&'static str> {
        self.enum_named("error")
            .and_then(|e| e.entries.iter().find(|(v, _)| *v == code))
            .map(|(_, n)| *n)
    }
}

#[derive(Debug)]
pub struct Protocols {
    pub ifaces: Vec<Iface>,
    by_name: HashMap<&'static str, usize>,
}

impl Protocols {
    pub fn get(&self, name: &str) -> Option<&Iface> {
        self.by_name.get(name).map(|i| &self.ifaces[*i])
    }

    pub fn index(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    /// The enum an argument refers to, from the interface `owner`.
    pub fn enum_for<'a>(&'a self, owner: &'a Iface, reference: &str) -> Option<&'a Enum> {
        match reference.split_once('.') {
            Some((iface, name)) => self.get(iface)?.enum_named(name),
            None => owner.enum_named(reference),
        }
    }
}

const TABLE: &str = include_str!("protocols.txt");

pub fn protocols() -> &'static Protocols {
    static P: OnceLock<Protocols> = OnceLock::new();
    P.get_or_init(parse)
}

fn parse() -> Protocols {
    let mut ifaces: Vec<Iface> = Vec::new();
    let mut protocol = "";
    for line in TABLE.lines() {
        let mut words = line.split(' ');
        let Some(kind) = words.next() else { continue };
        match kind {
            "P" => protocol = words.next().unwrap(),
            "I" => ifaces.push(Iface {
                name: words.next().unwrap(),
                version: words.next().unwrap().parse().unwrap(),
                protocol,
                requests: Vec::new(),
                events: Vec::new(),
                enums: Vec::new(),
            }),
            "R" | "E" => {
                let name = words.next().unwrap();
                let since = words.next().unwrap().parse().unwrap();
                let destructor = words.next().unwrap() == "1";
                let args = words.map(parse_arg).collect();
                let msg = Msg {
                    name,
                    since,
                    destructor,
                    args,
                };
                let iface = ifaces.last_mut().unwrap();
                if kind == "R" {
                    iface.requests.push(msg);
                } else {
                    iface.events.push(msg);
                }
            }
            "N" => {
                let name = words.next().unwrap();
                let bitfield = words.next().unwrap() == "1";
                let entries = words
                    .map(|w| {
                        let (v, n) = w.split_once(':').unwrap();
                        (v.parse::<i64>().unwrap() as u32, n)
                    })
                    .collect();
                ifaces.last_mut().unwrap().enums.push(Enum {
                    name,
                    bitfield,
                    entries,
                });
            }
            _ => {}
        }
    }
    let by_name = ifaces
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name, i))
        .collect();
    Protocols { ifaces, by_name }
}

fn parse_arg(word: &'static str) -> Arg {
    let mut parts = word.split(':');
    let name = parts.next().unwrap();
    let ty = match parts.next().unwrap() {
        "i" => Ty::Int,
        "u" => Ty::Uint,
        "f" => Ty::Fixed,
        "s" => Ty::Str,
        "o" => Ty::Obj,
        "n" => Ty::New,
        "a" => Ty::Arr,
        "h" => Ty::Fd,
        other => panic!("unknown argument type {other}"),
    };
    let mut arg = Arg {
        name,
        ty,
        iface: None,
        nullable: false,
        enum_ref: None,
    };
    for p in parts {
        if p == "?" {
            arg.nullable = true;
        } else if let Some(e) = p.strip_prefix('=') {
            arg.enum_ref = Some(e);
        } else {
            arg.iface = Some(p);
        }
    }
    arg
}

#[test]
fn the_protocol_table_reads() {
    let p = protocols();
    let surface = p.get("wl_surface").unwrap();
    assert!(surface.request("attach").is_some());
    assert!(surface.defines_error(2));
    let bind = p.get("wl_registry").unwrap().request("bind").unwrap().1;
    assert!(bind.untyped_new_id());
    assert!(p.get("limen_window_manager_v1").is_some());
    assert!(p.get("ext_image_copy_capture_manager_v1").is_some());
    let gamma = p.get("zwlr_gamma_control_v1").unwrap();
    assert!(gamma.request("set_gamma").is_some());
    assert!(gamma.defines_error(1));
}
