//! `limen` command line: arguments, backend choice, start-up.

use std::{path::PathBuf, process::ExitCode};

use limen::{Options, RunExtras, state::parse_size};

const USAGE: &str = "\
usage: limen [--backend headless|drm|nested] [--socket NAME] [--wm-socket NAME]
             [--size WxH] [--fallback-placement] [--screenshot-on-exit FILE.png]
             [--high-contrast] [--no-dmabuf] [--no-explicit-sync]

  --backend             output backend (default: headless; drm and nested are not implemented yet)
  --socket              Wayland socket name in $XDG_RUNTIME_DIR, or an absolute path
                        (default: $LIMEN_SOCKET, else the first free wayland-N)
  --wm-socket           the window manager's socket; only clients connecting there see
                        limen_window_manager_v1 (default: the socket's name with -wm appended)
  --size                headless output size in pixels (default: 1280x720)
  --fallback-placement  show windows no window manager has placed, in equal columns
  --screenshot-on-exit  save the last frame as PNG when stopped by SIGINT/SIGTERM
  --high-contrast       draw materials (glass) as opaque fills
  --no-dmabuf           do not offer zwp_linux_dmabuf_v1 (clients fall back to wl_shm)
  --no-explicit-sync    do not offer wp_linux_drm_syncobj_manager_v1";

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<(Options, RunExtras), String> {
    let mut options = Options {
        socket: std::env::var("LIMEN_SOCKET").ok().filter(|s| !s.is_empty()),
        ..Options::default()
    };
    let mut extras = RunExtras::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--backend" => options.backend = value("--backend")?.parse()?,
            "--socket" => options.socket = Some(value("--socket")?),
            "--wm-socket" => options.wm_socket = Some(value("--wm-socket")?),
            "--fallback-placement" => options.fallback_placement = true,
            "--size" => options.size = parse_size(&value("--size")?)?,
            "--screenshot-on-exit" => {
                extras.screenshot_on_exit = Some(PathBuf::from(value("--screenshot-on-exit")?))
            }
            "--high-contrast" => options.high_contrast = true,
            "--no-dmabuf" => options.dmabuf = false,
            "--no-explicit-sync" => options.explicit_sync = false,
            "-h" | "--help" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    Ok((options, extras))
}

fn main() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let (options, extras) = match parse_args(std::env::args().skip(1)) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    match limen::run(options, extras) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("limen: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limen::BackendKind;

    fn parse(args: &[&str]) -> Result<(Options, RunExtras), String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_all_arguments() {
        let (options, extras) = parse(&[
            "--backend",
            "headless",
            "--socket",
            "limen-test",
            "--size",
            "800x600",
            "--screenshot-on-exit",
            "/tmp/x.png",
            "--wm-socket",
            "limen-test-wm",
            "--fallback-placement",
        ])
        .unwrap();
        assert_eq!(options.backend, BackendKind::Headless);
        assert_eq!(options.socket.as_deref(), Some("limen-test"));
        assert_eq!(options.wm_socket.as_deref(), Some("limen-test-wm"));
        assert!(options.fallback_placement);
        assert_eq!(options.size, (800, 600));
        assert_eq!(extras.screenshot_on_exit, Some(PathBuf::from("/tmp/x.png")));
        assert!(!options.high_contrast);
        assert!(parse(&["--high-contrast"]).unwrap().0.high_contrast);
        assert!(options.dmabuf && options.explicit_sync);
        assert!(!parse(&["--no-dmabuf"]).unwrap().0.dmabuf);
        assert!(!parse(&["--no-explicit-sync"]).unwrap().0.explicit_sync);
    }

    #[test]
    fn names_the_unimplemented_backends() {
        assert_eq!(
            parse(&["--backend", "drm"]).unwrap().0.backend,
            BackendKind::Drm
        );
        assert_eq!(
            parse(&["--backend", "nested"]).unwrap().0.backend,
            BackendKind::Nested
        );
        assert!(parse(&["--backend", "x11"]).is_err());
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse(&["--size", "800"]).is_err());
        assert!(parse(&["--size", "0x600"]).is_err());
        assert!(parse(&["--socket"]).is_err());
        assert!(parse(&["--frobnicate"]).is_err());
    }
}
