//! What program a client is, read once when it connects.
//!
//! Some rules trust a layer surface for the program that made it: VictiDE's
//! password dialogs (`input::exclusive`), the portal's consent dialogs, the
//! edge sign drawn while another program's surface holds the keyboard
//! (`input::exclusive::Limen::keyboard_sign`). The program is read from
//! `/proc/PID/exe`, its arguments and its environment, by the process id the
//! socket's credentials give, at once when limen accepts the connection, and
//! the answer is kept for the client's life: never read later, when the
//! process could have ended and its number gone to another program. The
//! socket's own handle on the process (`SO_PEERPIDFD`) says whether the
//! process that connected still runs once it is read; if it ended first, the
//! number may already name another process, and the client counts as any
//! other program.
//!
//! A look's and a plugin's programs are known by their ancestry too, not
//! only by their own environment: a program whose environment was cleared
//! is a look's when a process it descends from is (the host of a look's
//! parts, a part, a process with the look's token, or the box the shell
//! runs a look's part's programs in, `victi:look`), and a plugin's when one
//! carries the plugin's id or is a plugin's box (`victi:plugin`). A
//! program that forks twice and lets the middle process end leaves its
//! parents, but not the box: its orphan goes to the box's first process,
//! which keeps the name. A process's name in `/proc/PID/comm` only that
//! process sets, and its parent's number in `/proc/PID/stat` anyone may
//! read, so the walk needs nothing the program could hide. If the walk
//! cannot be read twice, the client is taken for a plugin's.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

/// What program a client is (see the module documentation).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Program {
    /// Any other program, one not read (handed in by the launcher, in a
    /// sandbox), or one whose process ended before it was read.
    #[default]
    Other,
    /// A client in limen's own process (a test's).
    Limen,
    /// A plugin's program (`VICTI_PLUGIN_ID` in its environment or in that
    /// of a process it descends from, or below a plugin's box). It is
    /// held as a look's is ([`Program::is_held`]).
    Plugin,
    /// scaena running VictiDE's own scenes: started with `--own-scene`, or
    /// a host of VictiDE's own scenes (`scaena host --answer-as
    /// victi-host.…` or `victi-host-private.…`), not a look's (no
    /// `--look-part`, no `VICTI_LOOK_TOKEN` in its environment).
    ShellScene,
    /// A look's: scaena running a look's part (`--look-part`) or the host
    /// of a look's parts (`scaena host --answer-as victi-host-look.…`), or
    /// any program a look started, or a look of the shell's own
    /// (`VICTI_LOOK_TOKEN` in its environment), or a program below any of
    /// those or below the box a look's part's programs run in. It sees
    /// none of the globals that type or read for the person
    /// (`protocol::security::LOOK_WITHHELD`), and its surfaces never
    /// inhibit the window manager's shortcuts or lock the pointer.
    Look,
    /// scaena running anything else: a scene of the person's own.
    Scene,
    /// The desktop portal (`victi-portal`): its consent dialogs.
    Portal,
}

/// The program file name of VictiDE's scenes.
pub const SCENES_PROGRAM: &str = "scaena";
/// The program file name of VictiDE's portal.
pub const PORTAL_PROGRAM: &str = "victi-portal";

/// The names the shell gives the hosts of its own scenes (`--answer-as`,
/// followed by `.PID.N`).
const OWN_HOSTS: [&str; 2] = ["victi-host", "victi-host-private"];

/// The name the shell gives the host of a look's parts.
const LOOK_HOST: &str = "victi-host-look";

/// The variable the shell gives every program a look runs, and a look of
/// its own.
const LOOK_TOKEN: &str = "VICTI_LOOK_TOKEN";

/// The variable the shell and the window manager give every program a
/// plugin runs.
const PLUGIN_ID: &str = "VICTI_PLUGIN_ID";

/// The names (`/proc/PID/comm`) of the boxes the shell and the window
/// manager run a plugin's programs and a look's part's programs in.
const PLUGIN_BOX: &str = "victi:plugin";
const LOOK_BOX: &str = "victi:look";

/// How far up the walk goes before it gives up (and the client counts as
/// a plugin's).
const MOST_ANCESTORS: usize = 256;

impl Program {
    /// Whether it is VictiDE's own: its scenes, its portal, or limen's own
    /// process.
    pub fn is_own(self) -> bool {
        matches!(self, Self::Limen | Self::ShellScene | Self::Portal)
    }

    /// Whether it is held to what a look's part may do: a look's or a
    /// plugin's (see [`Program::Look`]).
    pub fn is_held(self) -> bool {
        matches!(self, Self::Look | Self::Plugin)
    }
}

/// What program the peer of `stream` is: read now, once (see the module
/// documentation).
pub fn of_stream(stream: &std::os::unix::net::UnixStream) -> Program {
    let Ok(credentials) = rustix::net::sockopt::socket_peercred(stream) else {
        return Program::Other;
    };
    let pid = credentials.pid.as_raw_nonzero().get();
    if pid == std::process::id() as i32 {
        return Program::Limen;
    }
    let pidfd = peer_pidfd(stream);
    let program = read(pid);
    match pidfd {
        // The process that connected ran all the while: the number named it.
        Some(fd) if !ended(&fd) => program,
        Some(_) => Program::Other,
        // A kernel without `SO_PEERPIDFD` (before 6.5): read as it is.
        None => program,
    }
}

/// The socket's handle on the process at its other end.
fn peer_pidfd(stream: &std::os::unix::net::UnixStream) -> Option<OwnedFd> {
    const SO_PEERPIDFD: libc::c_int = 77;
    let mut fd: libc::c_int = -1;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `fd` and `len` are valid for writes of the sizes given.
    let r = unsafe {
        libc::getsockopt(
            stream.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PEERPIDFD,
            (&raw mut fd).cast(),
            &raw mut len,
        )
    };
    // SAFETY: on success the kernel made `fd`, and it is ours to close.
    (r == 0 && fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Whether the process of a pidfd ended (a pidfd turns readable then).
fn ended(fd: &OwnedFd) -> bool {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid `pollfd`, no wait.
    let r = unsafe { libc::poll(&raw mut poll, 1, 0) };
    r != 0
}

/// The program of process `pid`, by its `/proc` files: its own, unless
/// it descends from a look's or a plugin's.
fn read(pid: i32) -> Program {
    if pid <= 0 {
        return Program::Other;
    }
    let held = ancestry(pid)
        .or_else(|| ancestry(pid))
        .unwrap_or(Some(Program::Plugin));
    if let Some(held) = held {
        return held;
    }
    read_own(pid)
}

/// Whether `pid` or a process it descends from (up to limen or init) is a
/// look's or a plugin's: `None` if the walk could not be read.
fn ancestry(pid: i32) -> Option<Option<Program>> {
    let me = std::process::id() as i32;
    let mut at = pid;
    for _ in 0..MOST_ANCESTORS {
        if at <= 1 || at == me {
            return Some(None);
        }
        // The name first: a box's process lets no one else read its
        // environment.
        let comm = std::fs::read(format!("/proc/{at}/comm")).ok()?;
        let comm = comm.strip_suffix(b"\n").unwrap_or(&comm);
        if comm == PLUGIN_BOX.as_bytes() {
            return Some(Some(Program::Plugin));
        }
        if comm == LOOK_BOX.as_bytes() {
            return Some(Some(Program::Look));
        }
        if at != pid {
            let held = read_own(at);
            if held.is_held() {
                return Some(Some(held));
            }
        }
        let stat = std::fs::read_to_string(format!("/proc/{at}/stat")).ok()?;
        at = stat[stat.rfind(')')? + 1..]
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()?;
    }
    None
}

/// The program of process `pid`, by its own `/proc` files only.
fn read_own(pid: i32) -> Program {
    let Some(exe) = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|exe| {
            let name = exe.file_name()?.to_str()?.to_owned();
            // A program replaced on disk while it runs (an upgrade).
            Some(name.strip_suffix(" (deleted)").unwrap_or(&name).to_owned())
        })
    else {
        return Program::Other;
    };
    let words = |file: &str| -> Vec<String> {
        std::fs::read(format!("/proc/{pid}/{file}"))
            .unwrap_or_default()
            .split(|b| *b == 0)
            .filter(|w| !w.is_empty())
            .map(|w| String::from_utf8_lossy(w).into_owned())
            .collect()
    };
    let args = if exe == SCENES_PROGRAM {
        words("cmdline")
    } else {
        Vec::new()
    };
    let env = words("environ");
    classify(&exe, &args, &env)
}

/// The program, from its file name, its arguments (the program's own name
/// first) and its environment (`NAME=VALUE`).
pub fn classify(exe: &str, args: &[String], env: &[String]) -> Program {
    let has = |name: &str| {
        env.iter()
            .any(|e| e.split_once('=').is_some_and(|(k, _)| k == name))
    };
    if has(LOOK_TOKEN) {
        return Program::Look;
    }
    if has(PLUGIN_ID) {
        return Program::Plugin;
    }
    if exe == PORTAL_PROGRAM {
        return Program::Portal;
    }
    if exe != SCENES_PROGRAM {
        return Program::Other;
    }
    let rest = args.get(1..).unwrap_or_default();
    // A host's name: the last `--answer-as` (the shell gives it after the
    // rest).
    let host = (rest.first().is_some_and(|a| a == "host"))
        .then(|| {
            rest.windows(2)
                .rev()
                .find(|w| w[0] == "--answer-as")
                .map(|w| w[1].as_str())
        })
        .flatten();
    let named = |name: &str, base: &str| {
        name.strip_prefix(base)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('.'))
    };
    let look = rest.iter().any(|a| a == "--look-part") || host.is_some_and(|h| named(h, LOOK_HOST));
    if look {
        return Program::Look;
    }
    let own_scene = rest.iter().any(|a| a == "--own-scene");
    let own_host = host.is_some_and(|h| OWN_HOSTS.iter().any(|base| named(h, base)));
    if own_scene || own_host {
        Program::ShellScene
    } else {
        Program::Scene
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    /// The processes this test descends from are nobody's look's or
    /// plugin's.
    #[test]
    fn a_process_of_nobodys_is_not_held() {
        // SAFETY: getppid cannot fail.
        let parent = unsafe { libc::getppid() };
        assert_eq!(ancestry(parent), Some(None));
    }

    #[test]
    fn a_looks_scenes_are_never_victides_own() {
        let none: Vec<String> = Vec::new();
        let own = [
            "scaena --scene /x/bar.plm --answer-as victi-bar --own-scene",
            "scaena host --answer-as victi-host.12.1",
            "scaena host --answer-as victi-host-private.12.3",
        ];
        for a in own {
            assert_eq!(
                classify("scaena", &words(a), &none),
                Program::ShellScene,
                "{a}"
            );
        }
        let looks = [
            // The host of a look's parts.
            "scaena host --answer-as victi-host-look.12.1",
            "scaena host --answer-as victi-host-look",
            // A look's part as a process of its own.
            "scaena --scene /x/bar.scn --look-part /x --own-scene",
        ];
        for a in looks {
            assert_eq!(classify("scaena", &words(a), &none), Program::Look, "{a}");
        }
        let others = [
            "scaena host --answer-as victi-host-lookalike",
            "scaena host --answer-as victi-hostile",
            "scaena --answer-as victi-host.1 host",
            // A scene of the person's own.
            "scaena --scene /x/mine.plm",
        ];
        for a in others {
            assert_eq!(classify("scaena", &words(a), &none), Program::Scene, "{a}");
        }
        // A program a look started, with its token: a look's, whatever it
        // says.
        let token = vec!["VICTI_LOOK_TOKEN=abc".to_owned()];
        assert_eq!(classify("scaena", &words(own[0]), &token), Program::Look);
        assert_eq!(classify("scaena", &words(own[1]), &token), Program::Look);
        assert_eq!(classify("wtype", &[], &token), Program::Look);
        // A plugin's program: held as a look's is.
        let plugin = vec!["VICTI_PLUGIN_ID=org.example.p".to_owned()];
        assert_eq!(classify("wtype", &[], &plugin), Program::Plugin);
        assert_eq!(classify("scaena", &words(own[1]), &plugin), Program::Plugin);
        assert!(Program::Plugin.is_held() && Program::Look.is_held());
        assert!(!Program::Plugin.is_own() && !Program::Other.is_held());
        assert_eq!(classify("victi-portal", &[], &none), Program::Portal);
        assert_eq!(classify("rofi", &[], &none), Program::Other);
        assert_eq!(classify("scaena-x", &words(own[0]), &none), Program::Other);
    }
}
