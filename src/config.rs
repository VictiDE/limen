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
//! | `[[output]]` mode, scale, position, transform, enabled | live: the outputs are laid out again (`output::management`); `--drm-mode`, `--scale` and a headless spec's values win |
//! | `[[output]]` vrr | live, DRM backend (`VRR_ENABLED` where the connector is `vrr_capable`); a no-op on the headless and nested backends; `"fullscreen"` counts as off for now (limen does not know which window the window manager made fullscreen) |
//! | `[motion]` spring stiffness, damping, enabled | live, for motion that starts afterwards |
//!
//! From the shared `victi.toml` (`[appearance]`), read and watched in the
//! same directory:
//!
//! | Setting | When |
//! |---|---|
//! | `reduced_motion` | live: motion the compositor starts by itself (its default motion) becomes a cut, whatever `[motion] enabled` says (`MotionConfig::resolve`); motion a window manager asks for explicitly is its own business |
//! | `high_contrast` | live: materials become opaque fills, and clients hear it (`limen_material_manager_v1.contrast`, the background-effect capabilities); `--high-contrast` keeps it on |
//! | `[render]` `gpu = "software"` | at start (headless) |
//! | `[render]` `max_blur_radius` (largest blur σ, logical pixels) | live |
//! | `[xwayland]` enabled, command | at start (with `--xwayland`) |

use std::path::{Path, PathBuf};

use smithay::input::keyboard::XkbConfig;
pub use victi_config::LimenConfig;
use victi_config::{Appearance, ConfigEvent, MotionConfig, OutputConfig, SharedConfig};

use crate::{Limen, Options, motion::Motion, motion::spring::Spring};

/// Settings the command line gave: the file does not change them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pinned {
    pub scale: bool,
    pub drm_mode: bool,
    pub software_gpu: bool,
    /// `--high-contrast`: on whatever `victi.toml` says.
    pub high_contrast: bool,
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

/// Reads `victi.toml` in `dir`; on an error, says so and uses the defaults.
pub fn load_shared(dir: &Path) -> SharedConfig {
    match victi_config::load_dir::<SharedConfig>(dir) {
        Ok(config) => config,
        Err(err) => {
            tracing::error!("{err}; using the default shared settings");
            SharedConfig::default()
        }
    }
}

/// The motion new targets get by default: `[motion]`, cut short by the
/// shared `reduced_motion`.
pub fn motion(motion: &MotionConfig, appearance: &Appearance) -> Motion {
    let motion = motion.resolve(appearance);
    if !motion.enabled {
        return Motion::Instant;
    }
    Motion::Spring(Spring {
        stiffness: motion.spring_stiffness,
        damping_ratio: motion.damping_ratio,
    })
}

/// Whether materials are drawn as opaque fills: `--high-contrast`, or the
/// shared `high_contrast`.
pub fn high_contrast(pinned: Pinned, appearance: &Appearance) -> bool {
    pinned.high_contrast || appearance.high_contrast
}

/// What only applies at start, into the options (command-line values
/// stay).
pub fn apply_to_options(options: &mut Options, config: &LimenConfig) {
    let pinned = options.clients.config.pinned;
    if !pinned.software_gpu && config.render.software() {
        options.software_gpu = true;
    }
    // `[[output]] mode` is applied per output (`output::management`), not
    // here: `--drm-mode` pins every output's mode, the file only its own.
    // The DRM backend gets the entries so that an output's first modeset
    // already has its mode (`--drm-mode` still wins there).
    let _ = pinned.drm_mode;
    options.drm.outputs = config.outputs.clone();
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
        self.refresh_keyboard_layouts();
        // Libinput devices; the outputs that come later.
        if let crate::backend::Backend::Drm(drm) = &mut self.backend {
            drm.apply_input_settings(&config.input);
            drm.set_output_config(&config.outputs);
        }
        // Cursor.
        self.clients
            .cursor
            .set_theme(&config.cursor.theme, config.cursor.size);
        // Motion for what starts moving from now on.
        self.clients.motion = config.motion;
        crate::motion::set_default_motion(motion(&config.motion, &self.clients.appearance));
        // Glass.
        self.renderer.max_blur_sigma = config.render.max_blur_radius.map(|r| r as f32);
        // Outputs: settings and layout. Changes a tool made through
        // wlr-output-management stand until the [[output]] entries change.
        if self.outputs.config != config.outputs {
            self.outputs.config = config.outputs.clone();
            self.outputs.overrides.clear();
        }
        self.outputs_changed();
        self.mark_changed();
    }

    /// Applies the shared settings of `victi.toml` (at start and on every
    /// change of the file): reduced motion and high contrast.
    pub fn apply_shared_config(&mut self, config: &SharedConfig) {
        let appearance = &config.appearance;
        if appearance.reduced_motion != self.clients.appearance.reduced_motion {
            tracing::info!(on = appearance.reduced_motion, "reduced motion");
        }
        crate::motion::set_default_motion(motion(&self.clients.motion, appearance));
        self.set_high_contrast(high_contrast(self.clients.config_pinned, appearance));
        self.clients.appearance = appearance.clone();
        self.mark_changed();
    }

    /// Watches `victi.toml` in `dir`; applies it on every change.
    pub fn watch_shared_config(&mut self, dir: &Path) {
        let (sender, channel) = calloop::channel::channel::<ConfigEvent<SharedConfig>>();
        let inserted = self.loop_handle.insert_source(channel, |event, _, state| {
            if let calloop::channel::Event::Msg(event) = event {
                match event {
                    ConfigEvent::Updated(config) => {
                        tracing::info!("shared settings applied");
                        state.apply_shared_config(&config);
                    }
                    ConfigEvent::Failed(err) => {
                        tracing::error!("{err}; keeping the last good shared settings")
                    }
                }
            }
        });
        if let Err(err) = inserted {
            tracing::error!("cannot watch the shared settings: {err}");
            return;
        }
        match victi_config::watch::<SharedConfig>(dir, move |event| {
            let _ = sender.send(event);
        }) {
            Ok(handle) => self.clients.shared_watch = Some(ConfigWatch(handle)),
            Err(err) => tracing::error!("cannot watch {}: {err}", dir.display()),
        }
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
        assert_eq!(options.drm.mode, None, "the file's mode is per output");
        assert_eq!(
            options.drm.outputs, config.outputs,
            "the DRM backend starts each output with its entry's mode"
        );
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
        let appearance = Appearance::default();
        assert_eq!(
            motion(&config.motion, &appearance),
            Motion::Spring(Spring::DEFAULT)
        );
        config.motion.enabled = false;
        assert_eq!(motion(&config.motion, &appearance), Motion::Instant);
    }

    #[test]
    fn the_shared_settings_reduce_motion_and_raise_contrast() {
        let reduced = Appearance {
            reduced_motion: true,
            high_contrast: true,
            ..Appearance::default()
        };
        // Reduced motion wins over `[motion] enabled = true`.
        assert_eq!(motion(&MotionConfig::default(), &reduced), Motion::Instant);
        assert!(high_contrast(Pinned::default(), &reduced));
        assert!(!high_contrast(Pinned::default(), &Appearance::default()));
        // `--high-contrast` keeps it on.
        let pinned = Pinned {
            high_contrast: true,
            ..Pinned::default()
        };
        assert!(high_contrast(pinned, &Appearance::default()));
    }
}
