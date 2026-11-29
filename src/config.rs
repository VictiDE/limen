//! `limen.toml`: limen's part of the settings (`victi-config`'s
//! `LimenConfig`), read at start and applied again whenever the file
//! changes, where that is safe.
//!
//! The file is `$XDG_CONFIG_HOME/victi/limen.toml` (or `--config-dir DIR`);
//! a missing file means the defaults, an invalid one is reported and the
//! last good settings stay (at start: the defaults). Command-line flags win
//! over the file, also after a reload ([`Pinned`]).
//!
//! | Setting | When |
//! |---|---|
//! | `[input.keyboard]` layout, variant, options, model, repeat | live: a new keymap goes to clients |
//! | `numlock` | at start |
//! | `[input.pointer]`, `[input.touchpad]` (libinput: speed, profile, natural scrolling, left-handed, tap, tap-and-drag, disable while typing, click and scroll methods; `--no-tap` and `--natural-scroll` win) | live, DRM backend |
//! | `scroll_factor` | live, DRM backend |
//! | `[cursor]` theme and size (`XCURSOR_THEME`/`XCURSOR_SIZE` win) | live |
//! | `[[output]]` scale | live |
//! | `[[output]]` mode | at start (DRM, unless `--drm-mode`) |
//! | `[[output]]` position, transform, vrr, enabled | not applied yet (one output, no rotation in the renderer) |
//! | `[motion]` spring stiffness, damping, enabled (and `reduced_motion` of `victi.toml`, not read yet) | live, for motion that starts afterwards |
//! | `[render]` `gpu = "software"` | at start (headless) |
//! | `[render]` `max_blur_radius` (largest blur σ, logical pixels) | live |
//! | `[xwayland]` enabled, command | at start (with `--xwayland`) |

use std::path::{Path, PathBuf};

use smithay::input::keyboard::XkbConfig;
pub use victi_config::LimenConfig;
use victi_config::{ConfigEvent, OutputConfig};

use crate::{Limen, Options, motion::Motion, motion::spring::Spring};

/// Settings the command line gave: the file does not change them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pinned {
    pub scale: bool,
    pub drm_mode: bool,
    pub software_gpu: bool,
}

/// Where the settings come from.
#[derive(Debug, Clone, Default)]
pub struct ConfigOptions {
    /// The directory of `limen.toml`, watched for changes; `None` reads
    /// nothing (tests).
    pub dir: Option<PathBuf>,
    pub pinned: Pinned,
}

/// The default directory: `$XDG_CONFIG_HOME/victi` or `~/.config/victi`.
pub fn default_dir() -> Option<PathBuf> {
    victi_config::config_dir()
}

/// Reads `limen.toml` in `dir`; on an error, says so and uses the defaults.
pub fn load(dir: &Path) -> LimenConfig {
    match victi_config::load_dir::<LimenConfig>(dir) {
        Ok(config) => config,
        Err(err) => {
            tracing::error!("{err}; using the default settings");
            LimenConfig::default()
        }
    }
}

/// The `[[output]]` entry for `output`, if one matches.
pub fn output_config<'a>(
    config: &'a LimenConfig,
    output: &smithay::output::Output,
) -> Option<&'a OutputConfig> {
    let physical = output.physical_properties();
    config.output_for(&output.name(), &physical.make, &physical.model, "")
}

/// The xkb settings of `[input.keyboard]`.
fn xkb(config: &LimenConfig) -> XkbConfig<'_> {
    let k = &config.input.keyboard;
    let opt = |s: &str| (!s.is_empty()).then(|| s.to_string());
    XkbConfig {
        rules: "",
        model: &k.model,
        layout: &k.layout,
        variant: &k.variant,
        options: opt(&k.options),
    }
}

/// The motion new targets get by default.
pub fn motion(config: &LimenConfig) -> Motion {
    if !config.motion.enabled {
        return Motion::Instant;
    }
    Motion::Spring(Spring {
        stiffness: config.motion.spring_stiffness,
        damping_ratio: config.motion.damping_ratio,
    })
}

/// What only applies at start, into the options (command-line values
/// stay).
pub fn apply_to_options(options: &mut Options, config: &LimenConfig) {
    let pinned = options.clients.config.pinned;
    if !pinned.software_gpu && config.render.software() {
        options.software_gpu = true;
    }
    if !pinned.drm_mode
        && options.drm.mode.is_none()
        && let Some(mode) = config
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == options.drm.connector.as_deref() || o.name.is_none())
            .and_then(|o| o.mode)
    {
        let text = match mode.refresh {
            Some(hz) => format!("{}x{}@{hz}", mode.width, mode.height),
            None => format!("{}x{}", mode.width, mode.height),
        };
        match text.parse() {
            Ok(mode) => options.drm.mode = Some(mode),
            Err(err) => tracing::warn!("output mode {text}: {err}"),
        }
    }
    match &mut options.clients.xwayland {
        Some(_) if !config.xwayland.enabled => {
            tracing::info!("[xwayland] enabled = false: not starting xwayland-satellite");
            options.clients.xwayland = None;
        }
        Some(xwayland)
            if xwayland.command == crate::xwayland::XwaylandOptions::default().command =>
        {
            xwayland.command = config.xwayland.command.clone();
        }
        _ => {}
    }
    if options.clients.cursor_theme.is_none() {
        options.clients.cursor_theme = Some(config.cursor.theme.clone());
    }
    if options.clients.cursor_size.is_none() {
        options.clients.cursor_size = Some(config.cursor.size);
    }
}

impl Limen {
    /// Applies the settings at start: what [`Limen::apply_config`] applies,
    /// and Num Lock.
    pub fn apply_config_at_start(&mut self, config: &LimenConfig) {
        self.apply_config(config);
        if config.input.keyboard.numlock
            && let Some(keyboard) = self.seat.get_keyboard()
        {
            let mut mods = keyboard.modifier_state();
            mods.num_lock = true;
            keyboard.set_modifier_state(mods);
        }
    }

    /// Applies the settings that can change while limen runs. Called at
    /// start and on every change of the file.
    pub fn apply_config(&mut self, config: &LimenConfig) {
        let pinned = self.clients.config_pinned;
        // Keyboard: keymap and repeat.
        if let Some(keyboard) = self.seat.get_keyboard() {
            let k = &config.input.keyboard;
            if let Err(err) = keyboard.set_xkb_config(self, xkb(config)) {
                tracing::error!(
                    layout = k.layout,
                    variant = k.variant,
                    "cannot load the keymap: {err}"
                );
            }
            keyboard.change_repeat_info(k.repeat_rate as i32, k.repeat_delay as i32);
        }
        // Libinput devices.
        if let crate::backend::Backend::Drm(drm) = &mut self.backend {
            drm.apply_input_settings(&config.input);
        }
        // Cursor.
        self.clients
            .cursor
            .set_theme(&config.cursor.theme, config.cursor.size);
        // Motion for what starts moving from now on.
        crate::motion::set_default_motion(motion(config));
        // Glass.
        self.renderer.max_blur_sigma = config.render.max_blur_radius.map(|r| r as f32);
        // Output scale.
        if !pinned.scale {
            let output = self.backend.output().clone();
            let scale = output_config(config, &output).map_or(1.0, |o| o.scale);
            if (output.current_scale().fractional_scale() - scale).abs() > 1e-9 {
                self.set_output_scale(scale);
            }
        }
        self.mark_changed();
    }

    /// Changes the output's scale while running: the scene's area, the
    /// layer arrangement and what clients are told.
    pub fn set_output_scale(&mut self, scale: f64) {
        let output = self.backend.output().clone();
        crate::protocol::clients::set_output_scale(&output, scale);
        let size = output
            .current_mode()
            .map(|m| {
                m.size
                    .to_f64()
                    .to_logical(output.current_scale().fractional_scale())
                    .to_i32_round()
            })
            .unwrap_or_default();
        self.scene.output_area = smithay::utils::Rectangle::new(output.current_location(), size);
        smithay::desktop::layer_map_for_output(&output).arrange();
        for root in self.scene_roots() {
            smithay::wayland::compositor::with_surface_tree_downward(
                &root,
                (),
                |_, _, _| smithay::wayland::compositor::TraversalAction::DoChildren(()),
                |surface, states, _| {
                    crate::protocol::surface::send_output_state(surface, states, &output)
                },
                |_, _, _| true,
            );
        }
        self.windows_changed();
        self.mark_changed();
    }

    /// Reads the settings and watches the file; applies them now and on
    /// every change.
    pub fn watch_config(&mut self, dir: PathBuf) {
        let (sender, channel) = calloop::channel::channel::<ConfigEvent<LimenConfig>>();
        let inserted = self.loop_handle.insert_source(channel, |event, _, state| {
            if let calloop::channel::Event::Msg(event) = event {
                match event {
                    ConfigEvent::Updated(config) => {
                        tracing::info!("settings applied");
                        state.apply_config(&config);
                    }
                    ConfigEvent::Failed(err) => {
                        tracing::error!("{err}; keeping the last good settings")
                    }
                }
            }
        });
        if let Err(err) = inserted {
            tracing::error!("cannot watch the settings: {err}");
            return;
        }
        match victi_config::watch::<LimenConfig>(&dir, move |event| {
            let _ = sender.send(event);
        }) {
            Ok(handle) => self.clients.config_watch = Some(ConfigWatch(handle)),
            Err(err) => tracing::error!("cannot watch {}: {err}", dir.display()),
        }
    }
}

/// Keeps the watcher alive.
pub struct ConfigWatch(#[allow(dead_code)] victi_config::WatchHandle);

impl std::fmt::Debug for ConfigWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConfigWatch")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_options_follow_the_file_unless_pinned() {
        let config = victi_config::load_str::<LimenConfig>(
            Path::new("limen.toml"),
            r#"
            [input.touchpad]
            tap = false
            natural_scroll = false
            [cursor]
            theme = "Adwaita"
            size = 32
            [render]
            gpu = "software"
            [xwayland]
            command = "/opt/satellite"
            [[output]]
            name = "DP-1"
            mode = "2560x1440@144"
            scale = 1.5
            "#,
        )
        .unwrap();
        let mut options = Options::default();
        options.clients.xwayland = Some(Default::default());
        options.drm.connector = Some("DP-1".into());
        apply_to_options(&mut options, &config);
        assert!(options.software_gpu);
        assert_eq!(options.drm.mode.unwrap().size, (2560, 1440));
        assert_eq!(options.clients.xwayland.unwrap().command, "/opt/satellite");
        assert_eq!(options.clients.cursor_theme.as_deref(), Some("Adwaita"));
        assert_eq!(options.clients.cursor_size, Some(32));

        // Pinned by the command line: kept.
        let mut options = Options::default();
        options.clients.config.pinned.software_gpu = true;
        options.clients.cursor_theme = Some("breeze_cursors".into());
        apply_to_options(&mut options, &config);
        assert!(!options.software_gpu);
        assert_eq!(
            options.clients.cursor_theme.as_deref(),
            Some("breeze_cursors")
        );
        assert!(options.clients.xwayland.is_none(), "not asked for");
    }

    #[test]
    fn disabled_motion_is_instant() {
        let mut config = LimenConfig::default();
        assert_eq!(motion(&config), Motion::Spring(Spring::DEFAULT));
        config.motion.enabled = false;
        assert_eq!(motion(&config), Motion::Instant);
    }
}
