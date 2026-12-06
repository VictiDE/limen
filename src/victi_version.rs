//! What a VictiDE program says it is, and which build of it is installed or
//! running.
//!
//! `NAME --version` prints `NAME X.Y.Z (VictiDE X.Y.Z, REVISION)` ([`line`]).
//! X.Y.Z is the crate's version, which is VictiDE's: every crate of every
//! VictiDE repository carries the version in victi-session's `VERSION`
//! (victi-session's `dev/set-version` writes them all; `--check` compares).
//! REVISION is the short commit of the crate's repository when it was built,
//! with `-dirty` when the tree had uncommitted changes, or `unknown`.
//!
//! The crate's `build.rs` finds the revision ([`build_script`]), from the
//! first of these that says it:
//! 1. `VICTI_REVISION`: one revision, for a build of one repository;
//! 2. the file `VICTI_REVISIONS` names: `REPO COMMIT` lines, as the packages'
//!    and the source tarball's `REVISIONS` (the crate's repository is the
//!    nearest of its directory and the directories above that is named there);
//! 3. `.git_archival.txt` at the top of the repository, as `git archive` (a
//!    tag's tarball) writes it: its `node:` line (export-subst; in a
//!    checkout the line is not filled in and is passed over);
//! 4. a `REVISIONS` file in a directory above the crate (the source tarball);
//! 5. git, in the crate's directory (with `-dirty`);
//! 6. else `unknown`.
//!
//! The program also carries [`STAMP`]: the same facts in a section of its own
//! (`victi_stamp`), which [`read_stamps`] finds in a binary without running
//! it, also through `/proc/PID/exe` of a running program whose file has been
//! replaced since it started. [`parts`] lists the programs of an
//! installation, the build of each and of each running copy: `victi-session
//! --version --all` prints it ([`table`]), the Settings About page shows it.
//! The running copies are those of the caller's session only ([`in_session`]:
//! `VICTI_SESSION_PID`, which the launcher gives every part), so a second
//! session of the same user (a `just try` window, a test session) is not
//! taken for a stale part of this one.
//!
//! VictiDE's programs share no crate for this: the same file is
//! `src/victi_version.rs` of every program crate, every such crate has the
//! same `build.rs`, and victi-session's `dev/set-version --check` (part of
//! `just check`) compares the copies with victi-session's
//! `launcher/src/victi_version.rs` and `launcher/build.rs`. Change them
//! together (victi-session's dev/README.md).

#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// The crate's version, which is VictiDE's.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The crate (package) this program is built from.
pub const PACKAGE: &str = env!("CARGO_PKG_NAME");

/// The commit the program was built from (see the head of this file).
pub const REVISION: &str = match option_env!("VICTI_BUILD_REVISION") {
    Some(r) => r,
    None => "unknown",
};

/// How a stamp starts.
const MAGIC: &[u8] = b"victi-stamp ";
/// A stamp's length: its text, then NULs.
const STAMP_LEN: usize = 128;
/// The ELF section the stamp is in.
const SECTION: &[u8] = b"victi_stamp";

/// `victi-stamp PACKAGE VERSION REVISION`, NUL padded, in a section of its
/// own: what [`read_stamps`] finds.
#[cfg_attr(target_os = "linux", unsafe(link_section = "victi_stamp"))]
pub static STAMP: [u8; STAMP_LEN] = stamp_bytes();

const fn stamp_bytes() -> [u8; STAMP_LEN] {
    let parts: [&[u8]; 6] = [
        MAGIC,
        PACKAGE.as_bytes(),
        b" ",
        VERSION.as_bytes(),
        b" ",
        REVISION.as_bytes(),
    ];
    let mut out = [0u8; STAMP_LEN];
    let (mut at, mut p) = (0, 0);
    while p < parts.len() {
        let mut i = 0;
        while i < parts[p].len() && at < STAMP_LEN - 1 {
            out[at] = parts[p][i];
            at += 1;
            i += 1;
        }
        p += 1;
    }
    out
}

/// A build of a program: its crate, version and revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    pub package: String,
    pub version: String,
    pub revision: String,
}

impl Stamp {
    /// This program's own.
    pub fn own() -> Stamp {
        // Read through black_box, so that the stamp is not folded away and
        // stays in the binary for read_stamps.
        Stamp::parse(std::hint::black_box(&STAMP)).unwrap_or_else(|| Stamp {
            package: PACKAGE.into(),
            version: VERSION.into(),
            revision: REVISION.into(),
        })
    }

    /// The stamp at the start of `bytes`.
    pub fn parse(bytes: &[u8]) -> Option<Stamp> {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let text = std::str::from_utf8(bytes[..end].strip_prefix(MAGIC)?).ok()?;
        let mut w = text.split(' ');
        let (package, version, revision) = (w.next()?, w.next()?, w.next()?);
        if w.next().is_some() || package.is_empty() || version.is_empty() || revision.is_empty() {
            return None;
        }
        Some(Stamp {
            package: package.into(),
            version: version.into(),
            revision: revision.into(),
        })
    }

    /// `X.Y.Z REVISION`.
    pub fn short(&self) -> String {
        format!("{} {}", self.version, self.revision)
    }
}

/// `PROGRAM X.Y.Z (VictiDE X.Y.Z, REVISION)`: what `--version` prints.
pub fn line(program: &str) -> String {
    let s = Stamp::own();
    format!("{program} {v} (VictiDE {v}, {r})", v = s.version, r = s.revision)
}

/// Every stamp in the binary at `path` (an ELF file, 64-bit, little-endian;
/// none in anything else). A binary that links another part's library may
/// hold that part's stamp too: [`stamp_of`] picks by package.
pub fn read_stamps(path: &Path) -> std::io::Result<Vec<Stamp>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let mut head = [0u8; 64];
    if f.read_exact(&mut head).is_err() || &head[..4] != b"\x7fELF" || head[4] != 2 || head[5] != 1
    {
        return Ok(Vec::new());
    }
    let u16_at = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let u32_at = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize;
    let u64_at = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let (shoff, shentsize) = (u64_at(&head, 0x28), u16_at(&head, 0x3a));
    let (shnum, shstrndx) = (u16_at(&head, 0x3c), u16_at(&head, 0x3e));
    if shentsize < 64 || shnum == 0 || shstrndx >= shnum {
        return Ok(Vec::new());
    }
    let mut table = vec![0u8; shentsize * shnum];
    f.seek(SeekFrom::Start(shoff))?;
    f.read_exact(&mut table)?;
    let header = |i: usize| &table[i * shentsize..(i + 1) * shentsize];
    let mut read = |offset: u64, size: u64| -> std::io::Result<Vec<u8>> {
        if size > 1 << 24 {
            return Err(std::io::Error::other("section too large"));
        }
        let mut buf = vec![0u8; size as usize];
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(&mut buf)?;
        Ok(buf)
    };
    let names = read(u64_at(header(shstrndx), 24), u64_at(header(shstrndx), 32))?;
    let mut out = Vec::new();
    for i in 0..shnum {
        let h = header(i);
        let name = names.get(u32_at(h, 0)..).unwrap_or_default();
        let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
        // SHT_NOBITS (8) has no bytes in the file.
        if name != SECTION || u32_at(h, 4) == 8 {
            continue;
        }
        out.extend(stamps_in(&read(u64_at(h, 24), u64_at(h, 32))?));
    }
    Ok(out)
}

/// The stamps in a section's bytes.
fn stamps_in(bytes: &[u8]) -> Vec<Stamp> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(i) = bytes[at..].windows(MAGIC.len()).position(|w| w == MAGIC) {
        out.extend(Stamp::parse(&bytes[at + i..]));
        at += i + MAGIC.len();
    }
    out
}

/// The stamp of `package` in the binary at `path`.
pub fn stamp_of(path: &Path, package: &str) -> Option<Stamp> {
    read_stamps(path)
        .ok()?
        .into_iter()
        .find(|s| s.package == package)
}

/// The programs of an installation: (program, package, path below PREFIX).
pub const PARTS: &[(&str, &str, &str)] = &[
    ("limen", "limen", "bin/limen"),
    ("metator", "metator", "bin/metator"),
    ("scaena", "scaena", "bin/scaena"),
    ("victi-shell", "victi-shell", "bin/victi-shell"),
    ("victi-lock", "victi-lock", "bin/victi-lock"),
    ("victi-greeter", "victi-greeter", "bin/victi-greeter"),
    ("victi-portal", "victi-portal", "lib/victi-portal"),
    ("victi-config", "victi-config", "bin/victi-config"),
    ("victi-session", "victi-session", "bin/victi-session"),
    ("victi-settings", "victi-settings", "bin/victi-settings"),
    ("victi-look", "victi-look", "bin/victi-look"),
    ("victi-hypr", "victi-hypr", "lib/victi/compat/bin/victi-hypr"),
];

/// A running copy of a part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub pid: u32,
    /// Its build, read from `/proc/PID/exe`; `None` for one built before
    /// stamps (VictiDE 0.2.4 and older).
    pub stamp: Option<Stamp>,
    /// Its file was removed or replaced after it started (an upgrade).
    pub replaced: bool,
}

impl Running {
    /// Whether this copy is another build than `installed`.
    pub fn differs(&self, installed: Option<&Stamp>) -> bool {
        match (&self.stamp, installed) {
            (Some(a), Some(b)) if a != b => true,
            // The same stamp on another build of the same commit.
            (Some(a), Some(_)) => {
                self.replaced && (a.revision.ends_with("-dirty") || a.revision == "unknown")
            }
            (Some(_), None) | (None, Some(_)) => true,
            (None, None) => self.replaced,
        }
    }
}

/// A part of the installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub program: &'static str,
    /// Where it is installed, if it is.
    pub path: Option<PathBuf>,
    /// The installed build (`None`: not installed, or built before stamps).
    pub installed: Option<Stamp>,
    /// Its running copies (this user's, in this session, not this process).
    pub running: Vec<Running>,
}

impl Part {
    /// Whether a running copy is not the installed build.
    pub fn stale(&self) -> bool {
        self.path.is_some() && self.running.iter().any(|r| r.differs(self.installed.as_ref()))
    }
}

/// The prefix this program is installed in: `PREFIX/bin/NAME` or
/// `PREFIX/lib/NAME` (none for a build in a source tree).
pub fn prefix() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let dir = exe.parent()?;
    match dir.file_name()?.to_str()? {
        "bin" | "lib" => dir.parent().map(Path::to_path_buf),
        _ => None,
    }
}

/// The parts: installed below `prefix` (else found on `PATH`), and running.
pub fn parts(prefix: Option<&Path>) -> Vec<Part> {
    let names: Vec<&str> = PARTS.iter().map(|p| p.0).collect();
    let running = running(&names, own_session());
    PARTS
        .iter()
        .map(|&(program, package, rel)| {
            let path = prefix
                .map(|p| p.join(rel))
                .filter(|p| p.is_file())
                .or_else(|| on_path(program));
            Part {
                program,
                installed: path.as_deref().and_then(|p| stamp_of(p, package)),
                path,
                running: running
                    .iter()
                    .filter(|(name, _)| name == program)
                    .map(|(_, r)| Running {
                        stamp: r.stamp.clone().filter(|s| s.package == package),
                        ..r.clone()
                    })
                    .collect(),
            }
        })
        .collect()
}

/// A program on `PATH`.
fn on_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// The variable that names a session: the launcher's pid, which it gives
/// every part (victi-session's docs/session.md) and the user manager's and
/// D-Bus's activation environment.
pub const SESSION_VAR: &str = "VICTI_SESSION_PID";

/// The session this process is in: `VICTI_SESSION_PID` when it names a
/// running `victi-session`. None (started outside a session, or the
/// variable is stale): every process of the user counts.
pub fn own_session() -> Option<u32> {
    let pid: u32 = std::env::var(SESSION_VAR).ok()?.trim().parse().ok()?;
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let exe = exe.to_string_lossy();
    let file = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
    (file.rsplit('/').next() == Some("victi-session")).then_some(pid)
}

/// The value of `name` in a process's environment (`/proc/PID/environ`:
/// `NAME=VALUE` entries, NUL separated).
pub fn environ_value<'a>(environ: &'a [u8], name: &str) -> Option<&'a [u8]> {
    environ.split(|&b| b == 0).find_map(|v| {
        v.strip_prefix(name.as_bytes())?.strip_prefix(b"=")
    })
}

/// Whether process `pid`, whose environment is `environ` (None: it cannot
/// be read), is in `session` (the launcher's pid; None: every process is).
/// In it: the launcher itself and every process that carries its
/// `VICTI_SESSION_PID`, whoever started it (a part, a program a key binding
/// started, a D-Bus-activated portal). A process another launcher started
/// carries that one's pid; one started outside any session carries none.
/// An environment that cannot be read is not counted against it.
pub fn in_session(session: Option<u32>, pid: u32, environ: Option<&[u8]>) -> bool {
    let (Some(s), Some(env)) = (session, environ) else {
        return true;
    };
    pid == s
        || environ_value(env, SESSION_VAR)
            .and_then(|v| std::str::from_utf8(v).ok()?.trim().parse::<u32>().ok())
            == Some(s)
}

/// This user's processes (but this one) running one of `names` in
/// `session` ([`in_session`]), with the program's name: from
/// `/proc/PID/exe`, which only the owner can read.
fn running(names: &[&str], session: Option<u32>) -> Vec<(String, Running)> {
    let me = std::process::id();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let exe = e.path().join("exe");
        let Ok(target) = std::fs::read_link(&exe) else {
            continue;
        };
        let target = target.to_string_lossy().into_owned();
        let (file, replaced) = match target.strip_suffix(" (deleted)") {
            Some(t) => (t.to_owned(), true),
            None => (target, false),
        };
        let name = file.rsplit('/').next().unwrap_or_default().to_owned();
        if pid == me || !names.contains(&name.as_str()) {
            continue;
        }
        let environ = std::fs::read(e.path().join("environ")).ok();
        if !in_session(session, pid, environ.as_deref()) {
            continue;
        }
        // The first stamp of the binary's own package is picked by parts();
        // keep them all for that.
        let stamps = read_stamps(&exe).unwrap_or_default();
        let stamp = stamps
            .iter()
            .find(|s| PARTS.iter().any(|p| p.0 == name && p.1 == s.package))
            .cloned();
        out.push((name, Running { pid, stamp, replaced }));
    }
    out.sort_by_key(|(_, r)| r.pid);
    out
}

/// The record the packages write of what they were built from
/// (`PREFIX/share/doc/victi/REVISIONS`, before the meta package was renamed
/// `share/doc/victide/REVISIONS`).
pub fn package_record(prefix: &Path) -> Option<(PathBuf, String)> {
    ["share/doc/victi/REVISIONS", "share/doc/victide/REVISIONS"]
        .iter()
        .map(|rel| prefix.join(rel))
        .find_map(|p| std::fs::read_to_string(&p).ok().map(|t| (p, t)))
}

/// What `victi-session --version --all` prints: the parts, installed and
/// running, and whether the session must be restarted to run what is
/// installed.
pub fn table(parts: &[Part], record: Option<&(PathBuf, String)>) -> String {
    let mut out = format!("VictiDE {VERSION} (this program: {})\n", line(PACKAGE));
    let rows: Vec<[String; 3]> = parts
        .iter()
        .map(|p| {
            let installed = match (&p.path, &p.installed) {
                (None, _) => "not installed".to_owned(),
                (Some(_), Some(s)) => s.short(),
                (Some(_), None) => "no version stamp (an older build)".to_owned(),
            };
            let running = if p.running.is_empty() {
                "not running".to_owned()
            } else {
                p.running
                    .iter()
                    .map(|r| {
                        let build = r.stamp.as_ref().map_or("an older build".to_owned(), Stamp::short);
                        let what = if r.differs(p.installed.as_ref()) {
                            build
                        } else {
                            "the installed build".to_owned()
                        };
                        let replaced = if r.replaced { ", file replaced" } else { "" };
                        format!("{what} (pid {}{replaced})", r.pid)
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            [p.program.to_owned(), installed, running]
        })
        .collect();
    let width = |i: usize| rows.iter().map(|r| r[i].len()).max().unwrap_or(0).max(9);
    let (w0, w1) = (width(0), width(1));
    out.push_str(&format!("{:w0$}  {:w1$}  running\n", "program", "installed"));
    for r in &rows {
        out.push_str(&format!("{:w0$}  {:w1$}  {}\n", r[0], r[1], r[2]));
    }
    let stale: Vec<&str> = parts.iter().filter(|p| p.stale()).map(|p| p.program).collect();
    if stale.is_empty() {
        out.push_str("Every running part is the installed build.\n");
    } else {
        out.push_str(&format!(
            "Restart the session (log out and in): the running {} {} not the installed build.\n",
            stale.join(", "),
            if stale.len() == 1 { "is" } else { "are" }
        ));
    }
    if let Some((path, text)) = record {
        out.push_str(&format!("\nThe packages ({}):\n", path.display()));
        for l in text.lines().filter(|l| !l.trim().is_empty()) {
            out.push_str(&format!("  {l}\n"));
        }
    }
    out
}

// ── the build script's side ─────────────────────────────────────────────

/// What a program crate's build.rs runs: finds the revision and hands it to
/// the compiler as `VICTI_BUILD_REVISION`.
pub fn build_script() {
    println!("cargo:rerun-if-env-changed=VICTI_REVISION");
    println!("cargo:rerun-if-env-changed=VICTI_REVISIONS");
    for f in ["build.rs", "Cargo.toml", "src"] {
        println!("cargo:rerun-if-changed={f}");
    }
    let dir = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_default();
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let (revision, watch) = revision(&dir, &env);
    for w in watch {
        println!("cargo:rerun-if-changed={}", w.display());
    }
    println!("cargo:rustc-env=VICTI_BUILD_REVISION={revision}");
}

/// The revision of the crate in `dir` (the order is at the head of this
/// file), and the files to watch for a change of it.
pub fn revision(dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> (String, Vec<PathBuf>) {
    if let Some(r) = env("VICTI_REVISION") {
        return (short(r.trim()), Vec::new());
    }
    let listed = env("VICTI_REVISIONS").map(PathBuf::from).and_then(|file| {
        let r = from_record(&std::fs::read_to_string(&file).ok()?, dir)?;
        Some((r, file))
    });
    if let Some((r, file)) = listed {
        return (r, vec![file]);
    }
    for a in dir.ancestors() {
        let file = a.join(".git_archival.txt");
        if let Some(r) = std::fs::read_to_string(&file).ok().and_then(|t| from_archival(&t)) {
            return (r, vec![file]);
        }
    }
    for a in dir.ancestors().skip(1) {
        let file = a.join("REVISIONS");
        if let Some(r) = std::fs::read_to_string(&file).ok().and_then(|t| from_record(&t, dir)) {
            return (r, vec![file]);
        }
    }
    if let Some(found) = from_git(dir) {
        return found;
    }
    ("unknown".into(), Vec::new())
}

/// A commit as a revision: hashes cut to 7 characters, no blanks.
fn short(r: &str) -> String {
    let (hash, rest) = r.split_at(r.find('-').unwrap_or(r.len()));
    let hash = if hash.len() > 7 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        &hash[..7]
    } else {
        hash
    };
    format!("{hash}{rest}").replace(char::is_whitespace, "_")
}

/// The commit of `dir`'s repository in `REPO COMMIT` lines: the nearest of
/// `dir` and the directories above it that is named there.
fn from_record(text: &str, dir: &Path) -> Option<String> {
    let lines: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?, w.next()?))
        })
        .collect();
    dir.ancestors().find_map(|a| {
        let name = a.file_name()?.to_str()?;
        lines.iter().find(|(r, _)| *r == name).map(|(_, c)| short(c))
    })
}

/// The commit `git archive` wrote into `.git_archival.txt` (`node: HASH`).
fn from_archival(text: &str) -> Option<String> {
    let node = text.lines().find_map(|l| l.strip_prefix("node:"))?.trim();
    (node.len() >= 7 && node.bytes().all(|b| b.is_ascii_hexdigit())).then(|| short(node))
}

/// The commit of the git checkout `dir` is in, with `-dirty`.
fn from_git(dir: &Path) -> Option<(String, Vec<PathBuf>)> {
    let git = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            // Never write the index (a changed index would run this again).
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let head = git(&["rev-parse", "HEAD"])?;
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    let mut watch = Vec::new();
    let mut paths = vec!["HEAD".to_owned(), "index".to_owned(), "packed-refs".to_owned()];
    paths.extend(git(&["symbolic-ref", "-q", "HEAD"]));
    for p in paths {
        if let Some(f) = git(&["rev-parse", "--path-format=absolute", "--git-path", &p])
            .map(PathBuf::from)
            .filter(|f| f.exists())
        {
            watch.push(f);
        }
    }
    let suffix = if dirty { "-dirty" } else { "" };
    Some((format!("{}{suffix}", short(&head)), watch))
}

#[cfg(test)]
mod victi_version_tests {
    use super::*;

    /// A revision as `--version` may say it.
    fn is_revision(r: &str) -> bool {
        let hash = r.strip_suffix("-dirty").unwrap_or(r);
        r == "unknown" || (hash.len() == 7 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    #[test]
    fn the_line_says_the_version_twice_and_the_revision() {
        let l = line("prog");
        assert_eq!(l, format!("prog {VERSION} (VictiDE {VERSION}, {REVISION})"));
        assert!(is_revision(REVISION), "{l}");
        assert_eq!(Stamp::own().package, PACKAGE);
        assert_eq!(Stamp::own().version, VERSION);
    }

    #[test]
    fn the_stamp_is_in_the_binary() {
        let _ = line("keep the stamp");
        let exe = std::env::current_exe().unwrap();
        if cfg!(target_os = "linux") {
            assert_eq!(stamp_of(&exe, PACKAGE), Some(Stamp::own()), "{}", exe.display());
        }
    }

    #[test]
    fn stamps_are_read_from_section_bytes() {
        let mut bytes = Vec::from(&b"\0\0victi-stamp scaena 0.3.0 abc1234\0\0\0"[..]);
        bytes.extend_from_slice(b"victi-stamp metator 0.3.0-dev def5678-dirty\0");
        bytes.extend_from_slice(b"victi-stamp broken\0");
        let s = stamps_in(&bytes);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].package, "scaena");
        assert_eq!(s[1].short(), "0.3.0-dev def5678-dirty");
    }

    #[test]
    fn revisions_come_from_the_variables_the_records_and_archives() {
        assert_eq!(short("0123456789abcdef0123456789abcdef01234567"), "0123456");
        assert_eq!(short("0123456789-dirty"), "0123456-dirty");
        assert_eq!(short("v0.3.0"), "v0.3.0");
        assert_eq!(short("a b"), "a_b");
        let record = "limen 1111111aaaa\nvicti-shell 2222222bbbb\nvictide 0.3.0-1\n";
        let dir = Path::new("/build/src/victi-shell/supervisor");
        assert_eq!(from_record(record, dir).as_deref(), Some("2222222"));
        assert_eq!(from_record(record, Path::new("/x/metator")), None);
        assert_eq!(from_archival("node: 3333333cccc\n").as_deref(), Some("3333333"));
        assert_eq!(from_archival("node: $Format:%H$\n"), None);
        let env = |k: &str| (k == "VICTI_REVISION").then(|| "4444444dddd".to_owned());
        assert_eq!(revision(dir, &env).0, "4444444");

        let tmp = std::env::temp_dir().join(format!("victi-version-test-{}", std::process::id()));
        let crate_dir = tmp.join("victide-0.3.0/victi-shell/lock");
        std::fs::create_dir_all(&crate_dir).unwrap();
        std::fs::write(tmp.join("victide-0.3.0/REVISIONS"), record).unwrap();
        let none = |_: &str| None;
        assert_eq!(revision(&crate_dir, &none).0, "2222222");
        std::fs::write(tmp.join("victide-0.3.0/victi-shell/.git_archival.txt"), "node: 5555555eeee\n")
            .unwrap();
        assert_eq!(revision(&crate_dir, &none).0, "5555555");
        let file = tmp.join("revisions");
        std::fs::write(&file, "victi-shell 6666666ffff\n").unwrap();
        let env = |k: &str| (k == "VICTI_REVISIONS").then(|| file.display().to_string());
        assert_eq!(revision(&crate_dir, &env).0, "6666666");
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn a_running_copy_differs_from_another_build() {
        let s = |r: &str| Stamp {
            package: "limen".into(),
            version: "0.3.0".into(),
            revision: r.into(),
        };
        let run = |stamp: Option<Stamp>, replaced| Running { pid: 1, stamp, replaced };
        assert!(!run(Some(s("aaaaaaa")), true).differs(Some(&s("aaaaaaa"))));
        assert!(run(Some(s("aaaaaaa")), false).differs(Some(&s("bbbbbbb"))));
        assert!(run(Some(s("aaaaaaa-dirty")), true).differs(Some(&s("aaaaaaa-dirty"))));
        assert!(run(None, false).differs(Some(&s("aaaaaaa"))));
        assert!(!run(None, false).differs(None));
        assert!(run(None, true).differs(None));
        let part = Part {
            program: "limen",
            path: Some("/usr/bin/limen".into()),
            installed: Some(s("bbbbbbb")),
            running: vec![run(Some(s("aaaaaaa")), true)],
        };
        assert!(part.stale());
        let t = table(&[part], None);
        assert!(t.contains("Restart the session"), "{t}");
        assert!(t.contains("0.3.0 aaaaaaa (pid 1, file replaced)"), "{t}");
    }

    #[test]
    fn only_the_callers_session_is_counted() {
        let env = |v: &str| v.replace(' ', "\0").into_bytes();
        let ours = env("HOME=/h WAYLAND_DISPLAY=wayland-1 VICTI_SESSION_PID=100 PATH=/bin");
        let other = env("HOME=/h WAYLAND_DISPLAY=wayland-2 VICTI_SESSION_PID=200");
        let none = env("HOME=/h WAYLAND_DISPLAY=wayland-1");
        assert_eq!(environ_value(&ours, "VICTI_SESSION_PID"), Some(&b"100"[..]));
        assert_eq!(environ_value(&ours, "VICTI_SESSION"), None);
        assert_eq!(environ_value(&none, "VICTI_SESSION_PID"), None);
        // In a session: its parts, and its launcher (which has no variable of its own).
        assert!(in_session(Some(100), 5, Some(&ours)));
        assert!(in_session(Some(100), 100, Some(&none)));
        // Another session's parts, and a program started outside any session.
        assert!(!in_session(Some(100), 6, Some(&other)));
        assert!(!in_session(Some(100), 7, Some(&none)));
        assert!(!in_session(Some(100), 200, Some(&other)));
        // An environment that cannot be read is not held against it.
        assert!(in_session(Some(100), 8, None));
        // Outside a session (no launcher named): every process.
        assert!(in_session(None, 6, Some(&other)));
        assert!(in_session(None, 7, Some(&none)));
        // This test runs in no session of its own: whatever the variable
        // says, it names no running victi-session here unless one is.
        if let Some(s) = own_session() {
            let exe = std::fs::read_link(format!("/proc/{s}/exe")).unwrap();
            assert!(exe.to_string_lossy().contains("victi-session"), "{}", exe.display());
        }
    }
}
