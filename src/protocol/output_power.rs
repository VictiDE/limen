//! `wlr-output-power-management-unstable-v1`: powering monitors off and on
//! (DPMS), for the lock daemon's idle timeout and tools such as `wlopm`.
//!
//! - `get_output_power` on an output of the layout gives a control that
//!   says the output's mode at once and again whenever it changes, whoever
//!   changed it (another client, input waking the monitors,
//!   `output::power`). On an output that is not in the layout, or that the
//!   backend cannot power off (nested), the control is `failed` at once; an
//!   output that leaves the layout fails its controls.
//! - `set_mode(off)` powers the output off until the next input
//!   (`output::power`: any key or button pressed, the pointer moved, a
//!   touch); `set_mode(on)` powers it on. An unknown mode is the
//!   `invalid_mode` error. No client has exclusive control.
//! - Sandboxed clients (`wp_security_context_v1`) do not see the global:
//!   powering monitors off is the session's, not an app's.

use smithay::{
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols_wlr::output_power_management::v1::server::{
            zwlr_output_power_manager_v1::{self, ZwlrOutputPowerManagerV1},
            zwlr_output_power_v1::{self, ZwlrOutputPowerV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::GlobalId,
        },
    },
};

use crate::Limen;

const VERSION: u32 = 1;

/// The global and the controls clients hold.
#[derive(Debug)]
pub struct OutputPowerState {
    _global: GlobalId,
    controls: Vec<(ZwlrOutputPowerV1, WeakOutput)>,
}

impl OutputPowerState {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            _global: dh.create_global::<Limen, ZwlrOutputPowerManagerV1, ()>(VERSION, ()),
            controls: Vec::new(),
        }
    }
}

fn mode(on: bool) -> zwlr_output_power_v1::Mode {
    if on {
        zwlr_output_power_v1::Mode::On
    } else {
        zwlr_output_power_v1::Mode::Off
    }
}

impl Limen {
    /// `output` was powered off or on: every control of it hears so.
    pub(crate) fn output_power_changed(&mut self, output: &Output, on: bool) {
        self.output_power.controls.retain(|(c, _)| c.is_alive());
        for (control, weak) in &self.output_power.controls {
            if weak.upgrade().as_ref() == Some(output) {
                control.mode(mode(on));
            }
        }
    }

    /// `output` left the layout: its controls are no longer valid.
    pub(crate) fn output_power_gone(&mut self, output: &Output) {
        self.output_power.controls.retain(|(control, weak)| {
            let gone = weak.upgrade().is_none_or(|o| &o == output);
            if gone && control.is_alive() {
                control.failed();
            }
            !gone && control.is_alive()
        });
    }

    /// Live controls (debug state).
    pub(crate) fn output_power_controls(&self) -> usize {
        self.output_power
            .controls
            .iter()
            .filter(|(c, _)| c.is_alive())
            .count()
    }
}

impl GlobalDispatch<ZwlrOutputPowerManagerV1, ()> for Limen {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrOutputPowerManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::security::may_see(&client, "zwlr_output_power_manager_v1")
    }
}

impl Dispatch<ZwlrOutputPowerManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrOutputPowerManagerV1,
        request: zwlr_output_power_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwlr_output_power_manager_v1::Request::GetOutputPower { id, output } => {
                let output = Output::from_resource(&output);
                let weak = output.as_ref().map(Output::downgrade);
                let control = data_init.init(id, weak.clone());
                let usable = output
                    .as_ref()
                    .filter(|o| state.scene.has_output(o) && state.backend.output_power_capable());
                match usable {
                    Some(output) => {
                        control.mode(mode(!state.power.is_off(output)));
                        state.output_power.controls.retain(|(c, _)| c.is_alive());
                        state
                            .output_power
                            .controls
                            .push((control, output.downgrade()));
                    }
                    None => control.failed(),
                }
            }
            zwlr_output_power_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputPowerV1, Option<WeakOutput>> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        control: &ZwlrOutputPowerV1,
        request: zwlr_output_power_v1::Request,
        output: &Option<WeakOutput>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwlr_output_power_v1::Request::SetMode { mode } => {
                let on = match mode {
                    WEnum::Value(zwlr_output_power_v1::Mode::On) => true,
                    WEnum::Value(zwlr_output_power_v1::Mode::Off) => false,
                    _ => {
                        control.post_error(
                            zwlr_output_power_v1::Error::InvalidMode,
                            "no such power mode",
                        );
                        return;
                    }
                };
                // A control that failed is inert.
                let live = state
                    .output_power
                    .controls
                    .iter()
                    .any(|(c, _)| c == control);
                if let Some(output) = output.as_ref().and_then(WeakOutput::upgrade)
                    && live
                    && !state.set_output_power(&output, on, "a client asked")
                {
                    control.failed();
                    state.output_power.controls.retain(|(c, _)| c != control);
                }
            }
            zwlr_output_power_v1::Request::Destroy => {
                state.output_power.controls.retain(|(c, _)| c != control);
            }
            _ => {}
        }
    }
}
