//! `limen` command line: arguments, backend choice, start-up.

use std::{path::PathBuf, process::ExitCode};

// The same file in every VictiDE program: never reformatted here (see its head).
#[rustfmt::skip]
mod victi_version;

use limen::{BackendKind, Options, RunExtras, state::parse_size};

const USAGE: &str = "\
usage: limen [--backend headless|drm|nested] [--socket NAME] [--wm-socket NAME]
             [--launcher-fd N [--allow-any-lock-client]] [--shell-fd N] [--state-file NAME]
             [--size WxH] [--outputs SPEC,... | --output SPEC...] [--nested-outputs N]
             [--fallback-placement] [--screenshot-on-exit FILE.png]
             [--debug-socket NAME] [--high-contrast] [--no-dmabuf] [--no-explicit-sync]
             [--scale S] [--draw-cursor] [--xwayland [--xwayland-command PATH]]
             [--config-dir DIR | --no-config]
             [DRM options] [--nested-present auto|wsi|shm]
             [--kiosk -- COMMAND [ARG...]]
       limen debug NAME REQUEST...
       limen --version | --features
       limen --drm-probe [--drm-device PATH] [--drm-connector NAME] [--drm-mode MODE]
             [--drm-format FORMAT]

  --backend             output backend (default: nested when WAYLAND_DISPLAY is set, that is
                        inside a Wayland session, else drm; tests name headless)
  --socket              Wayland socket name in $XDG_RUNTIME_DIR, or an absolute path
                        (default: $LIMEN_SOCKET, else the first free wayland-N)
  --wm-socket           the window manager's socket; only clients connecting there see
                        limen_window_manager_v1 (default: the socket's name with -wm appended)
  --launcher-fd N       the session launcher's channel (an inherited Unix socket): the window
                        manager and the lock program are handed in over it, no window-manager
                        socket is bound, and only the lock program may lock (docs/architecture.md)
  --allow-any-lock-client  with --launcher-fd, still let any unsandboxed client lock
  --shell-fd N          the shell's channel (an inherited Unix socket): the connections of the
                        scenes the shell starts are handed in over it; only those are VictiDE's
                        own (docs/architecture.md, Who is VictiDE's own)
  --state-file NAME     where the lock state (`locked` or `unlocked`) is written at start and
                        at every lock and unlock, and left at exit: a name in $XDG_RUNTIME_DIR
                        or an absolute path (default: the socket's path with .state appended)
  --version             print `limen VERSION (VictiDE VERSION, REVISION)` and exit
  --features            print the optional features this limen has, one per line, and exit
  --size                headless output size in pixels, and the nested window's size when the
                        host leaves it to limen (default: 1280x720)
  --outputs SPEC,...    headless outputs, one per spec: WIDTHxHEIGHT[@SCALE][+X+Y][:key=value]...
                        with keys hz, transform (normal, 90, 180, 270, flipped, flipped-90, ...),
                        name, make, model, serial; e.g. 1280x720,1920x1080@1.5+1280+0:hz=144
                        (default: one of --size)
  --output SPEC         one headless output; repeat for more
  --nested-outputs N    nested backend: N windows, one output each (default: 1)
  --scale               headless output scale, fractions allowed (default: 1)
  --draw-cursor         draw the cursor into headless frames (the DRM backend always does)
  --xwayland            start xwayland-satellite on the first free display and print DISPLAY=:N
  --xwayland-command    the program serving X11 clients (default: xwayland-satellite)
  --config-dir          where limen.toml is (default: $XDG_CONFIG_HOME/victi); it is
                        watched and applied live where possible; flags win over it
  --no-config           read no settings file
  --fallback-placement  show windows no window manager has placed, in equal columns
  --screenshot-on-exit  save the last frame as PNG when stopped by SIGINT/SIGTERM
  --high-contrast       draw materials (glass) as opaque fills
  --material-budget MS  the GPU time a client's material shader or a look's effect may take in a
                        frame before the watchdog counts it (default: 6; docs/material-shaders.md)
  --no-dmabuf           do not offer zwp_linux_dmabuf_v1 (clients fall back to wl_shm)
  --no-explicit-sync    do not offer wp_linux_drm_syncobj_manager_v1
  --debug-socket        serve the debug socket (state as JSON, screenshots, injected input)
                        under this name in $XDG_RUNTIME_DIR, or at this absolute path
  --kiosk -- COMMAND    run COMMAND as the one client: its windows full-screen on every
                        output, no window manager needed; SIGTERM goes to it, and limen
                        exits with its exit status when it exits (login screen, one app)

  limen debug NAME REQUEST...  send one request to a debug socket and print the reply:
                        state | screenshot PATH | dump DIR | key CODE press|release |
                        pointer X Y | button CODE press|release

DRM backend (see docs/drm.md):
  --drm-probe           print what the DRM backend would do on this machine and exit;
                        never becomes DRM master, never changes what is on screen
  --drm-device PATH     the card node (default: the seat's primary GPU)
  --drm-connector NAME  the connector to drive, e.g. HDMI-A-1 (default: the first connected)
  --drm-mode MODE       WIDTHxHEIGHT or WIDTHxHEIGHT@HZ (default: the preferred mode)
  --drm-format FORMAT   auto (10 bits if possible), 8bit, xrgb8888, xbgr8888, argb8888,
                        abgr8888, xrgb2101010 or xbgr2101010 (default: auto)
  --drm-allocator A     vulkan or gbm: only this allocator for scan-out buffers
                        (default: vulkan, then gbm)
  --drm-no-fence        wait for the GPU before each commit instead of IN_FENCE_FD
  --drm-vrr             variable refresh rate where the monitor supports it
  --drm-draw-at-once    draw each frame as soon as it is asked for, not as late
                        before the vblank as the measured frame time allows
  --drm-direct-scanout  show an opaque full-screen client buffer on the primary plane
                        without composing (off until proven on a display)
  --drm-cursor-plane    as LIMEN_CURSOR_PLANE=on: the cursor plane, every fallback to
                        the composed cursor a warning (off by default on DRM until it
                        has run on a display; LIMEN_CURSOR_PLANE=off|on|auto, auto
                        is off on DRM for now)
  --drm-keep-frame-on-exit  leave the last frame on the monitors when limen exits, for the
                        next compositor to take over without a blank (Linux 6.9; default
                        in kiosk mode); --drm-blank-on-exit turns it off
  --no-tap              no tap to click on touchpads
  --natural-scroll      natural scrolling

Nested backend (see docs/nested.md): a window (app id limen) in the compositor WAYLAND_DISPLAY
  names.
  Ctrl+Alt+G grabs and releases the host's input (shortcuts inhibited, pointer confined).
  --nested-present P    auto (Vulkan WSI where the GPU can present to the window, else wl_shm),
                        wsi or shm (default: auto)";

/// The optional features of this limen, for `--features`: what a program
/// starting limen can probe for (one name per line, exit status 0).
const FEATURES: &[&str] = &[
    // --launcher-fd: the window manager and the lock program handed in.
    "launcher-fd",
    // Replies on the launcher channel (accepted roles, locked/unlocked).
    "launcher-replies",
    // limen exits with status 4 when the launcher channel closes.
    "launcher-gone-exit",
    // --shell-fd: VictiDE's own scenes and looks' scenes handed in.
    "shell-fd",
    // The launcher channel's `p`: the portal's process, as a pidfd.
    "launcher-portal",
    // --allow-any-lock-client.
    "allow-any-lock-client",
    // Exit status 3 when stopped (or panicking) while locked.
    "exit-while-locked",
    // --state-file: the lock state written to a file.
    "state-file",
    // --kiosk -- COMMAND.
    "kiosk",
    // --xwayland (xwayland-satellite).
    "xwayland",
    // --debug-socket.
    "debug-socket",
    // The backends.
    "backend-headless",
    "backend-nested",
    "backend-drm",
    // --drm-probe.
    "drm-probe",
    // --drm-keep-frame-on-exit / --drm-blank-on-exit.
    "drm-keep-frame",
    // --high-contrast.
    "high-contrast",
    // The GPU memory report: SIGUSR2 writes SOCKET.gpu-memory.txt and .json
    // next to the Wayland socket; the debug socket's `gpu-memory [table]`.
    "gpu-memory-report",
];

/// What the command line asks for.
struct Parsed {
    options: Options,
    extras: RunExtras,
    probe: bool,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Parsed, String> {
    let mut options = Options {
        socket: std::env::var("LIMEN_SOCKET").ok().filter(|s| !s.is_empty()),
        ..Options::default()
    };
    let mut extras = RunExtras::default();
    let mut probe = false;
    let mut config_dir = limen::config::default_dir();
    let mut backend = None;
    let mut keep_frame = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--backend" => backend = Some(value("--backend")?.parse()?),
            "--socket" => options.socket = Some(value("--socket")?),
            "--wm-socket" => options.wm_socket = Some(value("--wm-socket")?),
            "--fallback-placement" => options.fallback_placement = true,
            "--debug-socket" => extras.debug_socket = Some(value("--debug-socket")?),
            "--size" => options.size = parse_size(&value("--size")?)?,
            "--outputs" => {
                options
                    .outputs
                    .extend(limen::output::spec::parse_list(&value("--outputs")?)?);
            }
            "--output" => options.outputs.push(value("--output")?.parse()?),
            "--nested-outputs" => {
                let n: usize = value("--nested-outputs")?
                    .parse()
                    .map_err(|_| "--nested-outputs needs a number".to_string())?;
                if !(1..=8).contains(&n) {
                    return Err(format!("--nested-outputs {n} is out of range (1 to 8)"));
                }
                options.nested.outputs = n;
            }
            "--scale" => {
                let scale: f64 = value("--scale")?
                    .parse()
                    .map_err(|_| "--scale needs a number".to_string())?;
                if !(0.25..=8.0).contains(&scale) {
                    return Err(format!("--scale {scale} is out of range (0.25 to 8)"));
                }
                options.clients.scale = scale;
                options.clients.config.pinned.scale = true;
            }
            "--draw-cursor" => options.clients.draw_cursor = true,
            "--config-dir" => config_dir = Some(PathBuf::from(value("--config-dir")?)),
            "--no-config" => config_dir = None,
            "--xwayland" => {
                options
                    .clients
                    .xwayland
                    .get_or_insert_with(Default::default);
            }
            "--xwayland-command" => {
                options
                    .clients
                    .xwayland
                    .get_or_insert_with(Default::default)
                    .command = value("--xwayland-command")?;
            }
            "--screenshot-on-exit" => {
                extras.screenshot_on_exit = Some(PathBuf::from(value("--screenshot-on-exit")?))
            }
            "--high-contrast" => options.high_contrast = true,
            "--material-budget" => {
                let v = value("--material-budget")?;
                let ms: f64 = v
                    .parse()
                    .ok()
                    .filter(|ms: &f64| ms.is_finite() && *ms > 0.0)
                    .ok_or_else(|| {
                        format!("--material-budget: {v:?} is not a number of milliseconds")
                    })?;
                options.material_budget = std::time::Duration::from_secs_f64(ms / 1000.0);
            }
            "--drm-probe" => probe = true,
            "--drm-device" => options.drm.device = Some(PathBuf::from(value("--drm-device")?)),
            "--drm-connector" => options.drm.connector = Some(value("--drm-connector")?),
            "--drm-mode" => {
                options.drm.mode = Some(value("--drm-mode")?.parse()?);
                options.clients.config.pinned.drm_mode = true;
            }
            "--drm-format" => options.drm.format = value("--drm-format")?.parse()?,
            "--drm-allocator" => options.drm.allocator = Some(value("--drm-allocator")?.parse()?),
            "--drm-no-fence" => options.drm.no_fence = true,
            "--drm-vrr" => options.drm.vrr = true,
            "--drm-draw-at-once" => options.drm.draw_at_once = true,
            "--drm-direct-scanout" => options.drm.direct_scanout = true,
            "--drm-cursor-plane" => options.drm.cursor_plane = true,
            "--drm-keep-frame-on-exit" => keep_frame = Some(true),
            "--drm-blank-on-exit" => keep_frame = Some(false),
            "--no-tap" => {
                options.drm.input.tap = false;
                options.drm.input.pin_tap = true;
            }
            "--natural-scroll" => {
                options.drm.input.natural_scroll = true;
                options.drm.input.pin_natural_scroll = true;
            }
            "--nested-present" => options.nested.present = value("--nested-present")?.parse()?,
            "--no-dmabuf" => options.dmabuf = false,
            "--no-explicit-sync" => options.explicit_sync = false,
            "--kiosk" => {
                options.kiosk = true;
                extras.kiosk.get_or_insert_with(Vec::new);
            }
            "--" => {
                let command: Vec<String> = args.by_ref().collect();
                match &mut extras.kiosk {
                    Some(kiosk) if !command.is_empty() => *kiosk = command,
                    Some(_) => return Err("--kiosk -- needs a program".to_string()),
                    None => return Err(format!("-- comes after --kiosk\n{USAGE}")),
                }
            }
            "--launcher-fd" => {
                let fd: i32 = value("--launcher-fd")?
                    .parse()
                    .map_err(|_| "--launcher-fd needs a descriptor number".to_string())?;
                if fd < 3 {
                    return Err(format!("--launcher-fd {fd} is not an inherited descriptor"));
                }
                options.launcher_fd = Some(fd);
            }
            "--shell-fd" => {
                let fd: i32 = value("--shell-fd")?
                    .parse()
                    .map_err(|_| "--shell-fd needs a descriptor number".to_string())?;
                if fd < 3 {
                    return Err(format!("--shell-fd {fd} is not an inherited descriptor"));
                }
                options.shell_fd = Some(fd);
            }
            "--allow-any-lock-client" => options.allow_any_lock_client = true,
            "--state-file" => options.state_file = Some(value("--state-file")?),
            "-h" | "--help" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    options.drm.keep_frame_on_exit = keep_frame.unwrap_or(options.kiosk);
    if extras.kiosk.as_ref().is_some_and(Vec::is_empty) {
        return Err("--kiosk needs a program: --kiosk -- COMMAND [ARG...]".to_string());
    }
    options.backend = backend.unwrap_or_else(|| {
        BackendKind::automatic(std::env::var("WAYLAND_DISPLAY").ok().as_deref())
    });
    if let Some(dir) = &config_dir {
        let config = limen::config::load(dir);
        limen::config::apply_to_options(&mut options, &config);
    }
    options.clients.config.dir = config_dir;
    // The system's keyboard settings when limen.toml names no layout.
    options.clients.config.system_root = Some(PathBuf::from("/"));
    Ok(Parsed {
        options,
        extras,
        probe,
    })
}

/// The log filter: `RUST_LOG`, else `info`. wgpu logs details of the
/// adapter at info ("Found N cooperative matrix configurations supported by
/// wgpu") every time a device is made; those targets are
/// kept at warn unless `RUST_LOG` names one of them. calloop warns of an
/// event that came for a source removed in the same dispatch ("Received an
/// event for non-existent source": a client gone, an output unplugged), which
/// it then drops, as it should; kept at error the same way.
fn log_filter() -> tracing_subscriber::EnvFilter {
    const QUIET: &str = "wgpu_hal=warn,wgpu_core=warn,naga=warn,calloop=error";
    let spec = std::env::var("RUST_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "info".into());
    let spec = if spec.contains("wgpu") || spec.contains("naga") || spec.contains("calloop") {
        spec
    } else {
        format!("{spec},{QUIET}")
    };
    tracing_subscriber::EnvFilter::try_new(&spec)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(format!("info,{QUIET}")))
}

/// Counts what Rust holds, for the debug state's `memory` (`heap`).
#[global_allocator]
static ALLOCATOR: limen::heap::CountingAlloc = limen::heap::CountingAlloc;

fn main() -> ExitCode {
    limen::heap::CountingAlloc::installed();
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    // Capability probes: on standard output, status 0, nothing else done.
    match args.as_slice() {
        [flag] if flag == "--version" => {
            println!("{}", victi_version::line("limen"));
            return ExitCode::SUCCESS;
        }
        [flag] if flag == "--features" => {
            for feature in FEATURES {
                println!("{feature}");
            }
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    if args.first().map(String::as_str) == Some("debug") {
        let [_, name, request @ ..] = args.as_slice() else {
            eprintln!("usage: limen debug NAME REQUEST...");
            return ExitCode::from(2);
        };
        return match limen::debug::call(name, &request.join(" ")) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(err) => {
                eprintln!("limen: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    let Parsed {
        options,
        extras,
        probe,
    } = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let result = if probe {
        limen::backend::drm::probe::run(limen::backend::drm::probe::ProbeOptions {
            device: options.drm.device,
            mode: options.drm.mode,
            connector: options.drm.connector,
            format: options.drm.format,
        })
    } else {
        // A panic that unwinds out of the compositor while the session is
        // locked exits with the locked status too (the panic message is
        // printed by the hook). Aborts and signals cannot be caught; the
        // state file says what the lock was then.
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            limen::run_to_exit(options, extras)
        }));
        match run {
            // Kiosk mode: the program's status.
            Ok(Ok(Some(status))) => return ExitCode::from(status.clamp(0, 255) as u8),
            Ok(Ok(None)) => Ok(()),
            Ok(Err(err)) => Err(err),
            Err(_) if limen::SESSION_LOCKED.load(std::sync::atomic::Ordering::Acquire) => {
                eprintln!("limen: panicked while the session was locked");
                return ExitCode::from(limen::EXIT_WHILE_LOCKED);
            }
            Err(_) => {
                eprintln!("limen: panicked");
                return ExitCode::from(101);
            }
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.is::<limen::ExitedWhileLocked>() => {
            eprintln!("limen: {err:#}");
            ExitCode::from(limen::EXIT_WHILE_LOCKED)
        }
        Err(err) if err.is::<limen::LauncherGone>() => {
            eprintln!("limen: {err:#}");
            ExitCode::from(limen::EXIT_LAUNCHER_GONE)
        }
        Err(err) => {
            eprintln!("limen: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<(Options, RunExtras), String> {
        parse_args(args.iter().map(|s| s.to_string())).map(|p| (p.options, p.extras))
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
            "--debug-socket",
            "limen-test-debug",
        ])
        .unwrap();
        assert_eq!(options.backend, BackendKind::Headless);
        assert_eq!(options.socket.as_deref(), Some("limen-test"));
        assert_eq!(options.wm_socket.as_deref(), Some("limen-test-wm"));
        assert!(options.fallback_placement);
        assert_eq!(options.size, (800, 600));
        assert_eq!(extras.screenshot_on_exit, Some(PathBuf::from("/tmp/x.png")));
        assert_eq!(extras.debug_socket.as_deref(), Some("limen-test-debug"));
        assert!(!options.high_contrast);
        assert!(parse(&["--high-contrast"]).unwrap().0.high_contrast);
        assert!(options.dmabuf && options.explicit_sync);
        assert!(!parse(&["--no-dmabuf"]).unwrap().0.dmabuf);
        assert!(!parse(&["--no-explicit-sync"]).unwrap().0.explicit_sync);
        let (options, _) = parse(&["--launcher-fd", "5", "--allow-any-lock-client"]).unwrap();
        assert_eq!(options.launcher_fd, Some(5));
        assert!(options.allow_any_lock_client);
        assert!(parse(&["--launcher-fd", "1"]).is_err());
        assert!(parse(&["--launcher-fd", "x"]).is_err());
        let (options, _) = parse(&["--shell-fd", "6"]).unwrap();
        assert_eq!(options.shell_fd, Some(6));
        assert!(parse(&["--shell-fd", "2"]).is_err());
        let (options, _) = parse(&["--state-file", "limen.state"]).unwrap();
        assert_eq!(options.state_file.as_deref(), Some("limen.state"));
        let (options, _) = parse(&["--scale", "1.5", "--draw-cursor"]).unwrap();
        assert_eq!(options.clients.scale, 1.5);
        assert!(options.clients.draw_cursor);
        assert!(parse(&["--scale", "0"]).is_err());
    }

    #[test]
    fn parses_drm_options() {
        use limen::backend::drm::{alloc::Allocator, formats::FormatPreference};
        let parsed = parse_args(
            [
                "--drm-probe",
                "--drm-device",
                "/dev/dri/card1",
                "--drm-connector",
                "DP-2",
                "--drm-mode",
                "2560x1440@144",
                "--drm-format",
                "8bit",
                "--drm-allocator",
                "gbm",
                "--drm-no-fence",
                "--drm-vrr",
                "--no-tap",
                "--natural-scroll",
            ]
            .iter()
            .map(|s| s.to_string()),
        )
        .unwrap();
        assert!(parsed.probe);
        let drm = parsed.options.drm;
        assert_eq!(drm.device, Some(PathBuf::from("/dev/dri/card1")));
        assert_eq!(drm.connector.as_deref(), Some("DP-2"));
        assert_eq!(drm.mode.unwrap().size, (2560, 1440));
        assert_eq!(drm.format, FormatPreference::Eight);
        assert_eq!(drm.allocator, Some(Allocator::Gbm));
        assert!(drm.no_fence && drm.vrr && !drm.input.tap && drm.input.natural_scroll);
        assert!(parse(&["--drm-mode", "big"]).is_err());
        assert!(parse(&["--drm-allocator", "dumb"]).is_err());
        assert!(!parse_args(Vec::<String>::new()).unwrap().probe);
    }

    #[test]
    fn names_the_backends() {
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

    /// Without --backend: a window inside a Wayland session, else the
    /// console.
    #[test]
    fn chooses_the_backend_from_the_session() {
        assert_eq!(
            BackendKind::automatic(Some("wayland-1")),
            BackendKind::Nested
        );
        assert_eq!(BackendKind::automatic(Some("")), BackendKind::Drm);
        assert_eq!(BackendKind::automatic(None), BackendKind::Drm);
    }

    #[test]
    fn parses_nested_options() {
        use limen::backend::nested::present::PresentChoice;
        assert_eq!(parse(&[]).unwrap().0.nested.present, PresentChoice::Auto);
        assert_eq!(
            parse(&["--nested-present", "shm"])
                .unwrap()
                .0
                .nested
                .present,
            PresentChoice::Shm
        );
        assert_eq!(
            parse(&["--nested-present", "wsi"])
                .unwrap()
                .0
                .nested
                .present,
            PresentChoice::Wsi
        );
        assert!(parse(&["--nested-present", "x11"]).is_err());
    }

    #[test]
    fn parses_outputs() {
        let (options, _) = parse(&[
            "--outputs",
            "1280x720,1920x1080@1.5+1280+0",
            "--output",
            "800x600:transform=90",
            "--nested-outputs",
            "3",
        ])
        .unwrap();
        assert_eq!(options.outputs.len(), 3);
        assert_eq!(options.outputs[1].scale, Some(1.5));
        assert_eq!(
            options.outputs[2].transform,
            Some(smithay::utils::Transform::_90)
        );
        assert_eq!(options.nested.outputs, 3);
        assert!(parse(&["--outputs", "big"]).is_err());
        assert!(parse(&["--nested-outputs", "0"]).is_err());
    }

    #[test]
    fn parses_the_kiosk_command() {
        let (options, extras) = parse(&[
            "--backend",
            "headless",
            "--kiosk",
            "--",
            "foot",
            "-e",
            "--x",
        ])
        .unwrap();
        assert!(options.kiosk);
        assert_eq!(
            extras.kiosk,
            Some(vec!["foot".to_string(), "-e".into(), "--x".into()])
        );
        assert!(
            options.drm.keep_frame_on_exit,
            "kiosk mode keeps the last frame"
        );
        let blank = parse(&["--drm-blank-on-exit", "--kiosk", "--", "foot"])
            .unwrap()
            .0;
        assert!(!blank.drm.keep_frame_on_exit);
        assert!(!parse(&[]).unwrap().0.drm.keep_frame_on_exit);
        assert!(
            parse(&["--drm-keep-frame-on-exit"])
                .unwrap()
                .0
                .drm
                .keep_frame_on_exit
        );
        assert!(parse(&["--kiosk"]).is_err(), "no program");
        assert!(parse(&["--kiosk", "--"]).is_err(), "no program");
        assert!(parse(&["--", "foot"]).is_err(), "-- without --kiosk");
        assert!(!parse(&[]).unwrap().0.kiosk);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse(&["--size", "800"]).is_err());
        assert!(parse(&["--size", "0x600"]).is_err());
        assert!(parse(&["--socket"]).is_err());
        assert!(parse(&["--frobnicate"]).is_err());
    }
}
