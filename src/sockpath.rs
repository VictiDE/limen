//! Unix sockets at paths longer than a socket address holds.
//!
//! A socket address holds at most [`MAX_PATH`] bytes of path (`sun_path`, 108
//! bytes with its NUL). A runtime directory deep in a test's, a container's or
//! a build tree (a long `XDG_RUNTIME_DIR` or `TMPDIR`) passes that, and the
//! standard library's `bind` and `connect` then fail with "path must be
//! shorter than SUN_LEN", which callers that only log a failure turned into a
//! part without its socket (scaena's control socket: "the menu did not
//! open").
//!
//! [`bind`] and [`connect`] reach the same file through a short name of its
//! directory: `/proc/self/fd/N/NAME`, N a descriptor of the directory opened
//! for the call, which Linux resolves to the directory itself. The socket is
//! where the path says, so every program that uses these functions reaches
//! it, whatever the length of the path. Without that way (not Linux, no
//! `/proc`, a name too long by itself) the error names the path, its length
//! and the limit.
//!
//! VictiDE's parts share no crate for this: the same file is in every part
//! that binds or reaches a socket of the session (limen, metator, scaena,
//! victi-shell's supervisor and lock, victi-settings, victi-session's
//! launcher), and victi-session's `just check` compares the copies. Change
//! them together.

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

/// The most bytes of a path a socket address holds (`sun_path` less its NUL).
pub const MAX_PATH: usize = 107;

/// Binds a listening socket at `path`, however long it is.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    reach(path, |p| UnixListener::bind(p))
}

/// Connects to the socket at `path`, however long it is.
pub fn connect(path: &Path) -> io::Result<UnixStream> {
    reach(path, |p| UnixStream::connect(p))
}

/// Why `path` cannot be a socket's address as it is.
pub fn too_long(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "the socket path {} is {} bytes, over the {MAX_PATH} a socket address holds{why}; \
             use a shorter runtime directory (XDG_RUNTIME_DIR)",
            path.display(),
            path.as_os_str().len()
        ),
    )
}

fn reach<T>(path: &Path, call: impl Fn(&Path) -> io::Result<T>) -> io::Result<T> {
    if path.as_os_str().len() <= MAX_PATH {
        return call(path);
    }
    through_directory(path, call)
}

#[cfg(target_os = "linux")]
fn through_directory<T>(path: &Path, call: impl Fn(&Path) -> io::Result<T>) -> io::Result<T> {
    use std::os::fd::AsRawFd;
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(too_long(path, ""));
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    // Kept open for the call: the short path names it.
    let opened = std::fs::File::open(dir)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dir.display())))?;
    let short = Path::new("/proc/self/fd")
        .join(opened.as_raw_fd().to_string())
        .join(name);
    if short.as_os_str().len() > MAX_PATH {
        return Err(too_long(path, " (its last part alone is too long)"));
    }
    call(&short).map_err(|e| {
        if !Path::new("/proc/self/fd").is_dir() {
            too_long(path, " (and /proc, the way round it, is not mounted)")
        } else {
            io::Error::new(e.kind(), format!("{}: {e}", path.display()))
        }
    })
}

#[cfg(not(target_os = "linux"))]
fn through_directory<T>(path: &Path, _: impl Fn(&Path) -> io::Result<T>) -> io::Result<T> {
    Err(too_long(path, ""))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// A directory whose path is 200 bytes and more.
    fn long_dir(tag: &str) -> std::path::PathBuf {
        let mut dir = std::env::temp_dir().join(format!("sockpath-{tag}-{}", std::process::id()));
        while dir.as_os_str().len() < 200 {
            dir.push("a-rather-long-directory-name");
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_socket_deep_in_a_long_directory_is_bound_and_reached() {
        let dir = long_dir("long");
        let path = dir.join("control.sock");
        assert!(path.as_os_str().len() > MAX_PATH);
        assert!(UnixListener::bind(&path).is_err(), "std cannot, as it is");
        let listener = bind(&path).unwrap();
        assert!(path.exists(), "the socket is where its path says");
        let mut client = connect(&path).unwrap();
        let (mut served, _) = listener.accept().unwrap();
        client.write_all(b"hello").unwrap();
        drop(client);
        let mut said = String::new();
        served.read_to_string(&mut said).unwrap();
        assert_eq!(said, "hello");
        // Nobody listens any more: refused, not mistaken for too long.
        drop(listener);
        let refused = connect(&path).unwrap_err();
        assert_eq!(
            refused.kind(),
            io::ErrorKind::ConnectionRefused,
            "{refused}"
        );
        std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("sockpath-long-{}", std::process::id())),
        )
        .unwrap();
    }

    #[test]
    fn a_name_too_long_by_itself_is_said_with_the_path_and_the_limit() {
        let dir = long_dir("name");
        let path = dir.join("n".repeat(120));
        let e = bind(&path).unwrap_err();
        let message = e.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("107"), "{message}");
        std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("sockpath-name-{}", std::process::id())),
        )
        .unwrap();
    }

    #[test]
    fn a_short_path_is_bound_as_it_is() {
        let path = std::env::temp_dir().join(format!("sp-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        if path.as_os_str().len() > MAX_PATH {
            return;
        }
        let listener = bind(&path).unwrap();
        connect(&path).unwrap();
        drop(listener);
        std::fs::remove_file(&path).unwrap();
    }
}
