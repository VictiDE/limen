//! `wlr-output-management-unstable-v1`: tools such as `wlr-randr`,
//! `kanshi` and `wdisplays` read the outputs (heads, their modes, where they
//! are, their scale and transform) and change them.
//!
//! - Every output the backend has is a head, enabled or not; a head's
//!   modes are the backend's (a headless output also takes any size as a
//!   custom mode). The state goes out to every bound manager as the
//!   differences since it was last told, then `done` with a serial; after
//!   every dispatch, so a change from anywhere (hotplug, `limen.toml`, this
//!   protocol) reaches every tool.
//! - A configuration names every head (`enable_head` with its settings,
//!   `disable_head`); omitting one is the `unconfigured_head` protocol
//!   error, as the protocol says. One made with an old serial is
//!   `cancelled`. A mode of another head, a custom mode a backend cannot
//!   set, a scale out of 0.25 to 8, a position further than
//!   [`MAX_POSITION`] from the origin, or disabling every head `failed`s.
//! - An applied configuration becomes the outputs' settings from outside
//!   (`output::management::OutputOverride`): it wins over `limen.toml`
//!   until the `[[output]]` entries change, and the outputs are laid out
//!   again at once. Settings a configuration head leaves unset keep their
//!   value.
//! - Sandboxed clients (`wp_security_context_v1`) do not see the global.
//! - The objects a client holds (heads, modes, configurations) refer to
//!   their output weakly: a head of an unplugged output is `finished`, and
//!   a client that keeps it (one bound at version 1 or 2 cannot release it)
//!   keeps no output alive.

use std::sync::Mutex;

use smithay::{
    output::{Mode, Output, WeakOutput},
    reexports::{
        wayland_protocols_wlr::output_management::v1::server::{
            zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
            zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
            zwlr_output_head_v1::{self, AdaptiveSyncState, ZwlrOutputHeadV1},
            zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
            zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::{ClientId, GlobalId},
        },
    },
    utils::Transform,
};

use crate::{Limen, backend::ModeRequest};

const VERSION: u32 = 4;

/// How far from the origin an output may be placed (logical pixels).
pub const MAX_POSITION: u32 = 1 << 20;

/// What a head says, to send only differences.
#[derive(Debug, Clone, PartialEq)]
struct HeadState {
    name: String,
    description: String,
    physical_size: (i32, i32),
    make: Option<String>,
    model: Option<String>,
    serial: Option<String>,
    modes: Vec<Mode>,
    preferred: Option<Mode>,
    enabled: bool,
    current: Option<Mode>,
    position: (i32, i32),
    transform: Transform,
    scale: f64,
    adaptive_sync: bool,
}

struct ModeEntry {
    mode: Mode,
    object: ZwlrOutputModeV1,
}

struct HeadEntry {
    output: Output,
    object: ZwlrOutputHeadV1,
    modes: Vec<ModeEntry>,
    told: Option<HeadState>,
}

struct ManagerEntry {
    object: ZwlrOutputManagerV1,
    heads: Vec<HeadEntry>,
    /// The serial of the last `done`.
    serial: u32,
    stopped: bool,
}

/// The protocol's state.
pub struct OutputManagementState {
    pub global: GlobalId,
    managers: Vec<ManagerEntry>,
    /// Bumped with every change of the heads.
    serial: u32,
    /// The heads as last sent.
    last: Vec<(Output, HeadState)>,
}

impl std::fmt::Debug for OutputManagementState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputManagementState")
            .field("managers", &self.managers.len())
            .field("serial", &self.serial)
            .finish()
    }
}

impl OutputManagementState {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            global: dh.create_global::<Limen, ZwlrOutputManagerV1, ()>(VERSION, ()),
            managers: Vec::new(),
            serial: 1,
            last: Vec::new(),
        }
    }
}

/// A mode object's data: the head's output and the mode.
#[derive(Debug, Clone)]
pub struct ModeData {
    output: WeakOutput,
    mode: Mode,
}

/// A head object's data.
#[derive(Debug, Clone)]
pub struct HeadData {
    output: WeakOutput,
}

/// What a configuration says of one head.
#[derive(Debug, Clone, Default)]
struct HeadChange {
    enabled: bool,
    mode: Option<ModeRequest>,
    mode_of_other_head: bool,
    scale: Option<f64>,
    transform: Option<Transform>,
    position: Option<(i32, i32)>,
    adaptive_sync: Option<bool>,
}

/// A configuration object's data.
#[derive(Debug)]
pub struct ConfigData {
    serial: u32,
    heads: Mutex<Vec<(WeakOutput, std::sync::Arc<Mutex<HeadChange>>)>>,
    used: Mutex<bool>,
}

/// A configuration head object's data.
#[derive(Debug)]
pub struct ConfigHeadData {
    output: WeakOutput,
    change: std::sync::Arc<Mutex<HeadChange>>,
}

fn transform_to_wl(
    t: Transform,
) -> smithay::reexports::wayland_server::protocol::wl_output::Transform {
    use smithay::reexports::wayland_server::protocol::wl_output::Transform as W;
    match t {
        Transform::Normal => W::Normal,
        Transform::_90 => W::_90,
        Transform::_180 => W::_180,
        Transform::_270 => W::_270,
        Transform::Flipped => W::Flipped,
        Transform::Flipped90 => W::Flipped90,
        Transform::Flipped180 => W::Flipped180,
        Transform::Flipped270 => W::Flipped270,
    }
}

fn transform_from_wl(
    t: smithay::reexports::wayland_server::protocol::wl_output::Transform,
) -> Transform {
    use smithay::reexports::wayland_server::protocol::wl_output::Transform as W;
    match t {
        W::_90 => Transform::_90,
        W::_180 => Transform::_180,
        W::_270 => Transform::_270,
        W::Flipped => Transform::Flipped,
        W::Flipped90 => Transform::Flipped90,
        W::Flipped180 => Transform::Flipped180,
        W::Flipped270 => Transform::Flipped270,
        _ => Transform::Normal,
    }
}

impl Limen {
    /// The outputs the output-management protocol keeps entries for (heads
    /// of bound managers, the state last sent), by name; see
    /// `Limen::output_residue`.
    pub(crate) fn output_management_entries(&self) -> Vec<(&'static str, String)> {
        let om = &self.output_management;
        let mut out: Vec<(&'static str, String)> = om
            .last
            .iter()
            .map(|(o, _)| ("output management state", o.name()))
            .collect();
        for manager in &om.managers {
            out.extend(
                manager
                    .heads
                    .iter()
                    .map(|h| ("output management heads", h.output.name())),
            );
        }
        out
    }

    /// The heads as they are now.
    fn head_states(&self) -> Vec<(Output, HeadState)> {
        self.backend
            .outputs()
            .into_iter()
            .map(|output| {
                let [make, model, serial] = self.backend.output_identity(&output);
                let enabled = self.scene.has_output(&output);
                let mut modes = self.backend.output_modes(&output);
                let current = output.current_mode();
                if let Some(current) = current
                    && !modes.contains(&current)
                {
                    modes.push(current);
                }
                let physical = output.physical_properties();
                let description = format!(
                    "{} {} ({})",
                    make.as_deref().unwrap_or("Unknown"),
                    model.as_deref().unwrap_or("Unknown"),
                    output.name()
                );
                let location = output.current_location();
                let state = HeadState {
                    name: output.name(),
                    description,
                    physical_size: (physical.size.w, physical.size.h),
                    make,
                    model,
                    serial,
                    modes,
                    preferred: output.preferred_mode(),
                    enabled,
                    current: enabled.then_some(current).flatten(),
                    position: (location.x, location.y),
                    transform: output.current_transform(),
                    scale: output.current_scale().fractional_scale(),
                    adaptive_sync: self.output_settings(&output).vrr
                        && self.backend.output_vrr_capable(&output),
                };
                (output, state)
            })
            .collect()
    }

    /// Sends every bound manager what changed since it was last told. Called
    /// after every dispatch.
    pub(crate) fn output_management_refresh(&mut self) {
        if self.output_management.managers.is_empty() {
            return;
        }
        let heads = self.head_states();
        let om = &mut self.output_management;
        if heads != om.last {
            om.serial = om.serial.wrapping_add(1).max(1);
            om.last = heads.clone();
        }
        let dh = self.display_handle.clone();
        let serial = om.serial;
        for manager in &mut om.managers {
            if manager.stopped || !manager.object.is_alive() {
                continue;
            }
            let sent = update_manager(&dh, manager, &heads);
            if sent || manager.serial != serial {
                manager.serial = serial;
                manager.object.done(serial);
            }
        }
        om.managers.retain(|m| m.object.is_alive() && !m.stopped);
    }

    /// Checks a configuration against the heads; `Err` says why it fails.
    fn check_configuration(&self, data: &ConfigData) -> Result<Vec<(Output, HeadChange)>, String> {
        let heads = data.heads.lock().unwrap();
        let mut changes: Vec<(Output, HeadChange)> = Vec::new();
        for (output, change) in heads.iter() {
            let Some(output) = output.upgrade() else {
                return Err("an output of the configuration is gone".into());
            };
            changes.push((output, change.lock().unwrap().clone()));
        }
        if !changes.iter().any(|(_, c)| c.enabled) {
            return Err("every output would be off".into());
        }
        for (output, change) in &changes {
            if !self.backend.outputs().contains(output) {
                return Err(format!("{} is gone", output.name()));
            }
            if change.mode_of_other_head {
                return Err(format!("a mode of another head for {}", output.name()));
            }
            if let Some(ModeRequest::Size {
                width,
                height,
                refresh_mhz,
            }) = change.mode
            {
                let listed = self.backend.output_modes(output).iter().any(|m| {
                    m.size == (width as i32, height as i32).into()
                        && refresh_mhz.is_none_or(|r| (m.refresh - r as i32).abs() <= 500)
                });
                if !listed && !self.backend.custom_modes() {
                    return Err(format!("{} has no mode {width}x{height}", output.name()));
                }
                if width == 0 || height == 0 || width > 16384 || height > 16384 {
                    return Err(format!("{width}x{height} is not a size"));
                }
            }
            if let Some(scale) = change.scale
                && !(0.25..=8.0).contains(&scale)
            {
                return Err(format!("scale {scale} is out of range"));
            }
            // The layout adds margins and sizes to positions (`i32`): a
            // position near the ends of the type overflows.
            if let Some((x, y)) = change.position
                && (x.unsigned_abs() > MAX_POSITION || y.unsigned_abs() > MAX_POSITION)
            {
                return Err(format!("position {x},{y} is out of range"));
            }
        }
        Ok(changes)
    }

    /// Applies a checked configuration: the settings from outside, then the
    /// outputs laid out again.
    fn apply_configuration(&mut self, changes: Vec<(Output, HeadChange)>) {
        for (output, change) in changes {
            let entry = self.outputs.overrides.entry(output.name()).or_default();
            entry.enabled = Some(change.enabled);
            if change.enabled {
                if change.mode.is_some() {
                    entry.mode = change.mode;
                }
                if change.scale.is_some() {
                    entry.scale = change.scale;
                }
                if change.transform.is_some() {
                    entry.transform = change.transform;
                }
                if change.position.is_some() {
                    entry.position = change.position;
                }
                if change.adaptive_sync.is_some() {
                    entry.vrr = change.adaptive_sync;
                }
            }
        }
        self.outputs_changed();
    }
}

/// Brings one manager's heads in line with `heads`. Returns whether
/// anything was sent.
fn update_manager(
    dh: &DisplayHandle,
    manager: &mut ManagerEntry,
    heads: &[(Output, HeadState)],
) -> bool {
    let mut changed = false;
    let Ok(client) = dh.get_client(manager.object.id()) else {
        return false;
    };
    let version = manager.object.version();
    // Heads that went.
    manager.heads.retain(|entry| {
        if heads.iter().any(|(o, _)| o == &entry.output) {
            return true;
        }
        for mode in &entry.modes {
            mode.object.finished();
        }
        entry.object.finished();
        changed = true;
        false
    });
    for (output, state) in heads {
        let index = match manager.heads.iter().position(|h| &h.output == output) {
            Some(i) => i,
            None => {
                let Ok(object) = client.create_resource::<ZwlrOutputHeadV1, HeadData, Limen>(
                    dh,
                    version,
                    HeadData {
                        output: output.downgrade(),
                    },
                ) else {
                    continue;
                };
                manager.object.head(&object);
                manager.heads.push(HeadEntry {
                    output: output.clone(),
                    object,
                    modes: Vec::new(),
                    told: None,
                });
                manager.heads.len() - 1
            }
        };
        let entry = &mut manager.heads[index];
        if entry.told.as_ref() == Some(state) {
            continue;
        }
        changed = true;
        let old = entry.told.clone();
        let first = old.is_none();
        let head = &entry.object;
        if first {
            head.name(state.name.clone());
            head.description(state.description.clone());
            if state.physical_size.0 > 0 && state.physical_size.1 > 0 {
                head.physical_size(state.physical_size.0, state.physical_size.1);
            }
            if version >= 2 {
                if let Some(make) = &state.make {
                    head.make(make.clone());
                }
                if let Some(model) = &state.model {
                    head.model(model.clone());
                }
                if let Some(serial) = &state.serial {
                    head.serial_number(serial.clone());
                }
            }
        }
        // Modes: new ones (old ones stay; a mode that went is finished).
        entry.modes.retain(|m| {
            if state.modes.contains(&m.mode) {
                return true;
            }
            m.object.finished();
            false
        });
        for mode in &state.modes {
            if entry.modes.iter().any(|m| &m.mode == mode) {
                continue;
            }
            let Ok(object) = client.create_resource::<ZwlrOutputModeV1, ModeData, Limen>(
                dh,
                version,
                ModeData {
                    output: output.downgrade(),
                    mode: *mode,
                },
            ) else {
                continue;
            };
            head.mode(&object);
            object.size(mode.size.w, mode.size.h);
            if mode.refresh > 0 {
                object.refresh(mode.refresh);
            }
            if state.preferred == Some(*mode) {
                object.preferred();
            }
            entry.modes.push(ModeEntry {
                mode: *mode,
                object,
            });
        }
        let old_enabled = old.as_ref().map(|o| o.enabled);
        if old_enabled != Some(state.enabled) {
            head.enabled(i32::from(state.enabled));
        }
        if state.enabled {
            let differs =
                |f: &dyn Fn(&HeadState) -> bool| old.as_ref().is_none_or(|o| !o.enabled || f(o));
            if let Some(current) = state.current
                && differs(&|o| o.current != state.current)
                && let Some(m) = entry.modes.iter().find(|m| m.mode == current)
            {
                head.current_mode(&m.object);
            }
            if differs(&|o| o.position != state.position) {
                head.position(state.position.0, state.position.1);
            }
            if differs(&|o| o.transform != state.transform) {
                head.transform(transform_to_wl(state.transform));
            }
            if differs(&|o| o.scale != state.scale) {
                head.scale(state.scale);
            }
            if version >= 4 && differs(&|o| o.adaptive_sync != state.adaptive_sync) {
                head.adaptive_sync(if state.adaptive_sync {
                    AdaptiveSyncState::Enabled
                } else {
                    AdaptiveSyncState::Disabled
                });
            }
        }
        entry.told = Some(state.clone());
    }
    changed
}

impl GlobalDispatch<ZwlrOutputManagerV1, ()> for Limen {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrOutputManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let object = data_init.init(resource, ());
        state.output_management.managers.push(ManagerEntry {
            object,
            heads: Vec::new(),
            serial: 0,
            stopped: false,
        });
        state.output_management_refresh();
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::security::may_see(&client, "zwlr_output_manager_v1")
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        manager: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwlr_output_manager_v1::Request::CreateConfiguration { id, serial } => {
                data_init.init(
                    id,
                    ConfigData {
                        serial,
                        heads: Mutex::new(Vec::new()),
                        used: Mutex::new(false),
                    },
                );
            }
            zwlr_output_manager_v1::Request::Stop => {
                if let Some(entry) = state
                    .output_management
                    .managers
                    .iter_mut()
                    .find(|m| &m.object == manager)
                {
                    entry.stopped = true;
                }
                manager.finished();
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, manager: &ZwlrOutputManagerV1, _: &()) {
        state
            .output_management
            .managers
            .retain(|m| &m.object != manager);
    }
}

impl Dispatch<ZwlrOutputHeadV1, HeadData> for Limen {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZwlrOutputHeadV1,
        _: zwlr_output_head_v1::Request,
        _: &HeadData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        // Only release.
    }
}

impl Dispatch<ZwlrOutputModeV1, ModeData> for Limen {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZwlrOutputModeV1,
        _: zwlr_output_mode_v1::Request,
        _: &ModeData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        // Only release.
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ConfigData> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        config: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        data: &ConfigData,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_output_configuration_v1::{Error, Request};
        if *data.used.lock().unwrap() && !matches!(request, Request::Destroy) {
            config.post_error(Error::AlreadyUsed, "the configuration was already used");
            return;
        }
        let head_output =
            |head: &ZwlrOutputHeadV1| head.data::<HeadData>().map(|d| d.output.clone());
        match request {
            Request::EnableHead { id, head } => {
                let Some(output) = head_output(&head) else {
                    return;
                };
                let mut heads = data.heads.lock().unwrap();
                if heads.iter().any(|(o, _)| *o == output) {
                    config.post_error(
                        Error::AlreadyConfiguredHead,
                        "the head is configured already",
                    );
                    return;
                }
                let change = std::sync::Arc::new(Mutex::new(HeadChange {
                    enabled: true,
                    ..HeadChange::default()
                }));
                heads.push((output.clone(), std::sync::Arc::clone(&change)));
                data_init.init(id, ConfigHeadData { output, change });
            }
            Request::DisableHead { head } => {
                let Some(output) = head_output(&head) else {
                    return;
                };
                let mut heads = data.heads.lock().unwrap();
                if heads.iter().any(|(o, _)| *o == output) {
                    config.post_error(
                        Error::AlreadyConfiguredHead,
                        "the head is configured already",
                    );
                    return;
                }
                heads.push((
                    output,
                    std::sync::Arc::new(Mutex::new(HeadChange::default())),
                ));
            }
            Request::Apply | Request::Test => {
                *data.used.lock().unwrap() = true;
                let apply = matches!(request, Request::Apply);
                // Every head must be named.
                let named: Vec<WeakOutput> = data
                    .heads
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(o, _)| o.clone())
                    .collect();
                if state
                    .backend
                    .outputs()
                    .iter()
                    .any(|o| !named.iter().any(|n| o == n))
                {
                    if data.serial != state.output_management.serial {
                        // A head appeared since the client's serial.
                        config.cancelled();
                        return;
                    }
                    config.post_error(Error::UnconfiguredHead, "a head is not configured");
                    return;
                }
                if data.serial != state.output_management.serial {
                    config.cancelled();
                    return;
                }
                match state.check_configuration(data) {
                    Ok(changes) => {
                        if apply {
                            tracing::info!("applying an output configuration from a client");
                            state.apply_configuration(changes);
                        }
                        config.succeeded();
                    }
                    Err(why) => {
                        tracing::info!("an output configuration failed: {why}");
                        config.failed();
                    }
                }
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, ConfigHeadData> for Limen {
    fn request(
        _: &mut Self,
        _: &Client,
        head: &ZwlrOutputConfigurationHeadV1,
        request: zwlr_output_configuration_head_v1::Request,
        data: &ConfigHeadData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use zwlr_output_configuration_head_v1::{Error, Request};
        let mut change = data.change.lock().unwrap();
        match request {
            Request::SetMode { mode } => {
                if change.mode.is_some() {
                    head.post_error(Error::AlreadySet, "the mode is set already");
                    return;
                }
                match mode.data::<ModeData>() {
                    Some(m) if m.output == data.output => {
                        change.mode = Some(ModeRequest::Size {
                            width: m.mode.size.w as u32,
                            height: m.mode.size.h as u32,
                            refresh_mhz: (m.mode.refresh > 0).then_some(m.mode.refresh as u32),
                        });
                    }
                    _ => change.mode_of_other_head = true,
                }
            }
            Request::SetCustomMode {
                width,
                height,
                refresh,
            } => {
                if change.mode.is_some() {
                    head.post_error(Error::AlreadySet, "the mode is set already");
                    return;
                }
                if width <= 0 || height <= 0 || refresh < 0 {
                    head.post_error(Error::InvalidCustomMode, "not a mode");
                    return;
                }
                change.mode = Some(ModeRequest::Size {
                    width: width as u32,
                    height: height as u32,
                    refresh_mhz: (refresh > 0).then_some(refresh as u32),
                });
            }
            Request::SetPosition { x, y } => {
                if change.position.is_some() {
                    head.post_error(Error::AlreadySet, "the position is set already");
                    return;
                }
                change.position = Some((x, y));
            }
            Request::SetTransform { transform } => {
                if change.transform.is_some() {
                    head.post_error(Error::AlreadySet, "the transform is set already");
                    return;
                }
                match transform.into_result() {
                    Ok(t) => change.transform = Some(transform_from_wl(t)),
                    Err(_) => head.post_error(Error::InvalidTransform, "not a transform"),
                }
            }
            Request::SetScale { scale } => {
                if change.scale.is_some() {
                    head.post_error(Error::AlreadySet, "the scale is set already");
                    return;
                }
                if scale <= 0.0 {
                    head.post_error(Error::InvalidScale, "the scale is not positive");
                    return;
                }
                change.scale = Some(scale);
            }
            Request::SetAdaptiveSync { state } => {
                if change.adaptive_sync.is_some() {
                    head.post_error(Error::AlreadySet, "adaptive sync is set already");
                    return;
                }
                match state.into_result() {
                    Ok(s) => change.adaptive_sync = Some(s == AdaptiveSyncState::Enabled),
                    Err(_) => head.post_error(Error::InvalidAdaptiveSyncState, "not a state"),
                }
            }
            _ => {}
        }
    }
}
