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
//! | `[input.keyboard]` layout, variant, options, model, repeat | live: a new keymap goes to clients; without a `layout` in the file, the system's keyboard settings (below) |
//! | `numlock` | at start |
//! | `[input.pointer]`, `[input.touchpad]` (libinput: speed, profile, natural scrolling, left-handed, tap, tap-and-drag, disable while typing, click and scroll methods; `--no-tap` and `--natural-scroll` win) | live, DRM backend |
//! | `scroll_factor` | live, DRM backend |
//! | `[cursor]` theme and size (`XCURSOR_THEME`/`XCURSOR_SIZE` win) | live |
//! | `[[output]]` mode, scale, position, transform, enabled | live: the outputs are laid out again (`output::management`); `--drm-mode`, `--scale` and a headless spec's values win |
//! | `[[output]]` primary (at most one entry; read by limen itself until `victi-config` has the key, see [`Extras`]) | live: where what belongs to no output goes from now on; nothing moves |
//! | `[[output]]` vrr | live, DRM backend (`VRR_ENABLED` where the connector is `vrr_capable`); a no-op on the headless and nested backends; `"fullscreen"`: on while a full-screen window (the `fullscreen` state its client committed) is on the output, re-checked before every frame |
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
//! | `[render]` `material_shaders` (clients' material shaders, `limen_materials_v1` version 5; default `true`; read by limen itself until `victi-config` has the key, see [`Extras`]) | live: off, every shader in use and every new one is answered `failed` (its regions are the built-in glass) and clients that connect afterwards see the manager at version 4, without shaders; on again, clients that connect afterwards see version 5 |
//! | `[xwayland]` enabled, command | at start (with `--xwayland`) |
//! | `[capture]` `hide_secret` (secret windows as plain plates in screenshots, recordings and screen casts; default `true`, see `crate::capture`) | live, from the next frame |

//!
//! **The keymap's layouts**, in this order: `limen.toml`'s
//! `[input.keyboard] layout` when the file writes one (with its variant,
//! model and options); else the system's, as systemd-localed keeps them
//! (`localectl set-x11-keymap`): `/etc/X11/xorg.conf.d/00-keyboard.conf`'s
//! `XkbLayout`, `XkbVariant`, `XkbModel` and `XkbOptions`, else
//! `/etc/vconsole.conf`'s `XKBLAYOUT`, `XKBVARIANT`, `XKBMODEL` and
//! `XKBOPTIONS` (the file's `options` still apply when it writes them);
//! else `us`. The files are read, not localed over D-Bus, so the start
//! needs no bus; they are read at start and with every change of
//! `limen.toml` (not when only localed's files change).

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
    /// Where the system's keyboard settings are (`/` for the binary: its
    /// `etc/X11/xorg.conf.d/00-keyboard.conf` and `etc/vconsole.conf`);
    /// `None` reads none (tests, unless they give a directory).
    pub system_root: Option<PathBuf>,
}

/// An xkb keymap by its names, as localed or `limen.toml` give it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeymapNames {
    pub layout: String,
    pub variant: String,
    pub model: String,
    pub options: String,
}

/// The names in localed's X11 keyboard file (`Option "XkbLayout" "us,de"`
/// lines in its `InputClass` section).
pub fn parse_x11_keyboard_conf(text: &str) -> KeymapNames {
    let mut names = KeymapNames::default();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("Option") else {
            continue;
        };
        let quoted: Vec<&str> = rest.split('"').skip(1).step_by(2).collect();
        let [key, value, ..] = quoted.as_slice() else {
            continue;
        };
        let slot = match key.to_ascii_lowercase().as_str() {
            "xkblayout" => &mut names.layout,
            "xkbvariant" => &mut names.variant,
            "xkbmodel" => &mut names.model,
            "xkboptions" => &mut names.options,
            _ => continue,
        };
        *slot = value.to_string();
    }
    names
}

/// The names in `/etc/vconsole.conf`'s `XKB*` lines (systemd writes them
/// with the console keymap).
pub fn parse_vconsole(text: &str) -> KeymapNames {
    let mut names = KeymapNames::default();
    for line in text.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
        let slot = match key.trim() {
            "XKBLAYOUT" => &mut names.layout,
            "XKBVARIANT" => &mut names.variant,
            "XKBMODEL" => &mut names.model,
            "XKBOPTIONS" => &mut names.options,
            _ => continue,
        };
        *slot = value.to_string();
    }
    names
}

/// The system's keymap under `root`, as localed keeps it: its X11 file,
/// else the console's `XKB*` settings; `None` when neither names a layout.
pub fn localed_keymap(root: &Path) -> Option<KeymapNames> {
    let read = |path: &str| std::fs::read_to_string(root.join(path)).ok();
    if let Some(names) = read("etc/X11/xorg.conf.d/00-keyboard.conf")
        .map(|t| parse_x11_keyboard_conf(&t))
        .filter(|n| !n.layout.is_empty())
    {
        return Some(names);
    }
    read("etc/vconsole.conf")
        .map(|t| parse_vconsole(&t))
        .filter(|n| !n.layout.is_empty())
}

/// Whether `limen.toml` in `dir` writes `[input.keyboard] layout` (rather
/// than leaving it to the default).
pub fn writes_keyboard_layout(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("limen.toml")) else {
        return false;
    };
    let Ok(table) = text.parse::<toml::Table>() else {
        return false;
    };
    table
        .get("input")
        .and_then(|i| i.get("keyboard"))
        .and_then(|k| k.get("layout"))
        .is_some()
}

/// The keymap to load, and where it came from: `limen.toml`'s when it
/// writes a layout, else localed's (with the file's options if it writes
/// some), else the file's defaults.
pub fn keymap(
    config: &LimenConfig,
    written: bool,
    localed: Option<KeymapNames>,
) -> (KeymapNames, &'static str) {
    let k = &config.input.keyboard;
    let own = KeymapNames {
        layout: k.layout.clone(),
        variant: k.variant.clone(),
        model: k.model.clone(),
        options: k.options.clone(),
    };
    if written {
        return (own, "limen.toml");
    }
    match localed {
        Some(mut names) => {
            if !k.options.is_empty() {
                names.options = k.options.clone();
            }
            (names, "localed")
        }
        None => (own, "default"),
    }
}

/// The default directory: `$XDG_CONFIG_HOME/victi` or `~/.config/victi`.
pub fn default_dir() -> Option<PathBuf> {
    victi_config::config_dir()
}

/// What limen reads of `limen.toml` that `victi-config` does not have
/// yet: `[[output]] primary = true` (at most one entry). The schema it
/// needs from `victi-config`: `OutputConfig::primary: bool`, default
/// `false`, and a validation error when more than one entry says `true`.
/// Until then limen reads the key itself and hands `victi-config` the file
/// without it (the lines blanked, so error positions stay right); once
/// `victi-config` has it, this stays correct.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extras {
    /// The index of the `[[output]]` entry marked primary.
    pub primary: Option<usize>,
    /// `[render] material_shaders`: whether clients' material shaders are
    /// allowed (absent: they are).
    pub material_shaders: Option<bool>,
}

impl Extras {
    /// Whether clients' material shaders are allowed.
    pub fn material_shaders(&self) -> bool {
        self.material_shaders.unwrap_or(true)
    }
}

/// Takes the keys of [`Extras`] out of a `limen.toml` text: the text
/// without them, and what they said; an error for a value that is not a
/// boolean or for more than one primary entry.
pub fn split_extras(text: &str) -> Result<(String, Extras), String> {
    let table = text.parse::<toml::Table>().map_err(|e| e.to_string())?;
    let mut extras = Extras::default();
    if let Some(entries) = table.get("output").and_then(|o| o.as_array()) {
        for (i, entry) in entries.iter().enumerate() {
            match entry.get("primary") {
                None | Some(toml::Value::Boolean(false)) => {}
                Some(toml::Value::Boolean(true)) => {
                    if let Some(first) = extras.primary {
                        return Err(format!(
                            "limen.toml: [[output]] entries {} and {} are both primary; at most one may be",
                            first + 1,
                            i + 1
                        ));
                    }
                    extras.primary = Some(i);
                }
                Some(other) => {
                    return Err(format!(
                        "limen.toml: [[output]] entry {}: primary must be true or false, not {other}",
                        i + 1
                    ));
                }
            }
        }
    }
    match table.get("render").and_then(|r| r.get("material_shaders")) {
        None => {}
        Some(toml::Value::Boolean(on)) => extras.material_shaders = Some(*on),
        Some(other) => {
            return Err(format!(
                "limen.toml: [render] material_shaders must be true or false, not {other}"
            ));
        }
    }
    // Blank `primary = ...` lines inside `[[output]]` tables and
    // `material_shaders = ...` inside `[render]`.
    let mut in_output = false;
    let mut in_render = false;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            in_output = trimmed.starts_with("[[output]]");
            in_render = trimmed.starts_with("[render]");
        }
        let key = trimmed
            .split('=')
            .next()
            .map(str::trim)
            .filter(|_| trimmed.contains('='));
        if (in_output && key == Some("primary")) || (in_render && key == Some("material_shaders")) {
            out.push_str(if line.ends_with('\n') { "\n" } else { "" });
        } else {
            out.push_str(line);
        }
    }
    Ok((out, extras))
}

/// Reads `limen.toml` in `dir` with its [`Extras`]; a missing file is the
/// defaults.
pub fn read(dir: &Path) -> Result<(LimenConfig, Extras), String> {
    let path = dir.join("limen.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((LimenConfig::default(), Extras::default()));
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let (stripped, extras) = split_extras(&text)?;
    let config =
        victi_config::load_str::<LimenConfig>(&path, &stripped).map_err(|e| e.to_string())?;
    Ok((config, extras))
}

/// Reads `limen.toml` in `dir`; on an error, says so and uses the defaults.
pub fn load(dir: &Path) -> LimenConfig {
    load_with_extras(dir).0
}

/// [`load`] with the [`Extras`].
pub fn load_with_extras(dir: &Path) -> (LimenConfig, Extras) {
    match read(dir) {
        Ok(read) => read,
        Err(err) => {
            tracing::error!("{err}; using the default settings");
            Default::default()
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

/// The xkb settings of a keymap's names.
fn xkb(names: &KeymapNames) -> XkbConfig<'_> {
    let opt = |s: &str| (!s.is_empty()).then(|| s.to_string());
    XkbConfig {
        rules: "",
        model: &names.model,
        layout: &names.layout,
        variant: &names.variant,
        options: opt(&names.options),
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
        self.apply_keymap(config);
        if let Some(keyboard) = self.seat.get_keyboard() {
            let k = &config.input.keyboard;
            keyboard.change_repeat_info(k.repeat_rate as i32, k.repeat_delay as i32);
        }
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
        self.clients.motion = config.motion.clone();
        crate::motion::set_default_motion(motion(&config.motion, &self.clients.appearance));
        // Window animation shaders: read and checked again.
        self.apply_effect_config(&config.motion);
        // Glass.
        self.renderer.max_blur_sigma = config.render.max_blur_radius.map(|r| r as f32);
        // Secret windows as plates in captures (from the next frame).
        self.capture.hide_secret = config.capture.hide_secret;
        // Outputs: settings and layout. Changes a tool made through
        // wlr-output-management stand until the [[output]] entries change.
        if self.outputs.config != config.outputs {
            self.outputs.config = config.outputs.clone();
            self.outputs.overrides.clear();
        }
        self.outputs_changed();
        self.mark_changed();
    }

    /// Loads the keymap `config` asks for, or the system's (see the module
    /// documentation for the order). Called at start, with or without a
    /// settings file, and with every change of the file.
    pub fn apply_keymap(&mut self, config: &LimenConfig) {
        let written = self
            .clients
            .config_dir
            .as_deref()
            .is_some_and(writes_keyboard_layout);
        let localed = self.clients.system_root.as_deref().and_then(localed_keymap);
        let (names, source) = keymap(config, written, localed);
        if let Some(keyboard) = self.seat.get_keyboard() {
            match keyboard.set_xkb_config(self, xkb(&names)) {
                Ok(()) => {
                    if source != self.clients.keymap_source {
                        tracing::info!(
                            layout = names.layout,
                            variant = names.variant,
                            source,
                            "keymap"
                        );
                    }
                    self.clients.keymap_source = source;
                }
                Err(err) => tracing::error!(
                    layout = names.layout,
                    variant = names.variant,
                    source,
                    "cannot load the keymap: {err}"
                ),
            }
        }
        self.refresh_keyboard_layouts();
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
            crate::wakes::woke("config");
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

    /// Applies `limen.toml`'s settings and what limen reads of it itself
    /// ([`Extras`]: the primary output, whether clients' material shaders
    /// are allowed).
    pub fn apply_settings(&mut self, config: &LimenConfig, extras: &Extras) {
        self.outputs.primary_entry = extras.primary;
        self.set_material_shaders(extras.material_shaders());
        self.apply_config(config);
    }

    /// Reads the settings and watches the file; applies them now and on
    /// every change. The watcher only says that the file changed: it is
    /// read again here (`read`), with the keys `victi-config` does not
    /// know yet.
    pub fn watch_config(&mut self, dir: PathBuf) {
        let (sender, channel) = calloop::channel::channel::<ConfigEvent<LimenConfig>>();
        let reread = dir.clone();
        let inserted = self
            .loop_handle
            .insert_source(channel, move |event, _, state| {
                crate::wakes::woke("config");
                if let calloop::channel::Event::Msg(_) = event {
                    match read(&reread) {
                        Ok((config, extras)) => {
                            tracing::info!("settings applied");
                            state.apply_settings(&config, &extras);
                        }
                        Err(err) => tracing::error!("{err}; keeping the last good settings"),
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
    fn reads_the_keymaps_localed_keeps() {
        let x11 = r#"# Written by systemd-localed(8), read by systemd-localed and Xorg.
Section "InputClass"
        Identifier "system-keyboard"
        MatchIsKeyboard "on"
        Option "XkbLayout" "us,de"
        Option "XkbModel" "pc105"
        Option "XkbVariant" ",nodeadkeys"
        Option "XkbOptions" "grp:alt_shift_toggle"
EndSection
"#;
        assert_eq!(
            parse_x11_keyboard_conf(x11),
            KeymapNames {
                layout: "us,de".into(),
                variant: ",nodeadkeys".into(),
                model: "pc105".into(),
                options: "grp:alt_shift_toggle".into(),
            }
        );
        let vconsole = "KEYMAP=de\nXKBLAYOUT=de\nXKBMODEL=pc105\nXKBVARIANT=\"nodeadkeys\"\n";
        assert_eq!(
            parse_vconsole(vconsole),
            KeymapNames {
                layout: "de".into(),
                variant: "nodeadkeys".into(),
                model: "pc105".into(),
                options: String::new(),
            }
        );

        // The X11 file first, then the console's, else nothing.
        let root = std::env::temp_dir().join(format!("limen-keymap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("etc/X11/xorg.conf.d")).unwrap();
        assert_eq!(localed_keymap(&root), None);
        std::fs::write(root.join("etc/vconsole.conf"), vconsole).unwrap();
        assert_eq!(localed_keymap(&root).unwrap().layout, "de");
        std::fs::write(root.join("etc/X11/xorg.conf.d/00-keyboard.conf"), x11).unwrap();
        assert_eq!(localed_keymap(&root).unwrap().layout, "us,de");

        // limen.toml writes a layout, or not.
        assert!(!writes_keyboard_layout(&root));
        std::fs::write(
            root.join("limen.toml"),
            "version = 1\n[input.keyboard]\nrepeat_rate = 30\n",
        )
        .unwrap();
        assert!(!writes_keyboard_layout(&root));
        std::fs::write(
            root.join("limen.toml"),
            "version = 1\n[input.keyboard]\nlayout = \"fr\"\n",
        )
        .unwrap();
        assert!(writes_keyboard_layout(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_file_wins_then_localed_then_us() {
        let mut config = LimenConfig::default();
        let localed = KeymapNames {
            layout: "us,de".into(),
            ..KeymapNames::default()
        };
        assert_eq!(keymap(&config, false, Some(localed.clone())).0, localed);
        assert_eq!(keymap(&config, false, Some(localed.clone())).1, "localed");
        assert_eq!(keymap(&config, false, None).0.layout, "us");
        config.input.keyboard.layout = "fr".into();
        assert_eq!(keymap(&config, true, Some(localed.clone())).0.layout, "fr");
        // Options of the file apply to localed's layouts too.
        config.input.keyboard.options = "ctrl:nocaps".into();
        let (names, source) = keymap(&config, false, Some(localed));
        assert_eq!(
            (names.layout.as_str(), names.options.as_str(), source),
            ("us,de", "ctrl:nocaps", "localed")
        );
    }

    #[test]
    fn the_primary_output_is_read_beside_victi_config() {
        let text = "version = 1\n[[output]]\nname = \"DP-1\"\n\n[[output]]\nname = \"HDMI-A-1\"\nprimary = true # the main one\nscale = 1.5\n";
        let (stripped, extras) = split_extras(text).unwrap();
        assert_eq!(extras.primary, Some(1));
        assert!(!stripped.contains("primary"));
        assert_eq!(
            stripped.lines().count(),
            text.lines().count(),
            "line numbers kept"
        );
        let config =
            victi_config::load_str::<LimenConfig>(Path::new("limen.toml"), &stripped).unwrap();
        assert_eq!(config.outputs.len(), 2);
        assert_eq!(config.outputs[1].scale, 1.5);
        // Two primaries, or not a boolean: errors.
        let two = "version = 1\n[[output]]\nname = \"A\"\nprimary = true\n[[output]]\nname = \"B\"\nprimary = true\n";
        assert!(split_extras(two).unwrap_err().contains("both primary"));
        assert!(split_extras("[[output]]\nprimary = 1\n").is_err());
        // A key named primary elsewhere is not touched.
        let (other, extras) = split_extras("[appearance]\nprimary = true\n").unwrap();
        assert!(other.contains("primary") && extras.primary.is_none());
    }

    #[test]
    fn material_shaders_are_read_beside_victi_config() {
        let text = "version = 1\n[render]\nmax_blur_radius = 24\nmaterial_shaders = false\n[[output]]\nname = \"DP-1\"\n";
        let (stripped, extras) = split_extras(text).unwrap();
        assert_eq!(extras.material_shaders, Some(false));
        assert!(!extras.material_shaders());
        assert!(!stripped.contains("material_shaders"));
        assert_eq!(stripped.lines().count(), text.lines().count());
        let config =
            victi_config::load_str::<LimenConfig>(Path::new("limen.toml"), &stripped).unwrap();
        assert_eq!(config.render.max_blur_radius, Some(24));
        // Absent: allowed; not a boolean: an error.
        assert!(split_extras("version = 1\n").unwrap().1.material_shaders());
        assert!(split_extras("[render]\nmaterial_shaders = \"no\"\n").is_err());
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
