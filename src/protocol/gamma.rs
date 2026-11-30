// Parts of this file are adapted from niri (https://github.com/YaLTeR/niri),
// src/protocols/gamma_control.rs at commit 0e0d706c, Copyright (C) the niri authors, GPL-3.0-or-later.
// Modified for VictiDE by The VictiDE authors, 2026-11-30: limen's dispatch and
// backends, a bounded read of the table (no blocking read of the client's fd),
// `invalid_gamma` for a table of the wrong size, controls failed after the dispatch
// when their output goes or changes.

//! `wlr-gamma-control-unstable-v1`: a privileged client (`wlsunset`,
//! `gammastep`; later the shell's night light) sets the gamma ramps of an
//! output, as the display applies them after limen's frame
//! (`output::gamma`, `docs/color.md`).
//!
//! - One control per output: `get_gamma_control` on an output that has one
//!   already, an output the backend cannot set ramps on (nested; headless
//!   without the software path; a DRM CRTC without `GAMMA_LUT` or legacy
//!   gamma) or an output that is gone gets an inert object that is `failed`
//!   at once. A live one gets `gamma_size` (the CRTC's `GAMMA_LUT_SIZE`).
//! - `set_gamma`: the client's file must be a regular file (a memfd, a
//!   file in `/dev/shm` or the runtime directory) of exactly `3 × size`
//!   `u16`s; it is read with `pread` at offset 0, never mapped (a file
//!   shrunk under a mapping faults the reader, as found elsewhere by the
//!   fuzzer) and never read where reading could block (a pipe, a socket).
//!   Another size is the protocol's `invalid_gamma` error (as wlroots);
//!   a file that cannot be read, or a ramp the backend refuses, `failed`s
//!   the control and the output's ramp goes back to none.
//! - The ramp goes when the control does: `destroy`, the client going
//!   away, or `failed`. A control is `failed` after the dispatch in which
//!   its output goes (unplugged, disabled; a monitor plugged in again is a
//!   new output, as in niri) or its ramp size changes (another CRTC).
//! - Not for sandboxed clients (`protocol::security`): a ramp can make the
//!   screen black. A privileged client that sets an all-zero ramp gets a
//!   black screen; that is accepted (and logged). The session lock and the
//!   greeter leave the ramp as it is.

use std::os::fd::OwnedFd;

use smithay::{
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols_wlr::gamma_control::v1::server::{
            zwlr_gamma_control_manager_v1::{self, ZwlrGammaControlManagerV1},
            zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId,
        },
    },
};

use crate::{Limen, output::gamma::GammaRamp};

const VERSION: u32 = 1;

/// The live controls, one per output at most. Failed and inert ones are
/// not kept.
#[derive(Debug, Default)]
pub struct GammaControls {
    controls: Vec<Control>,
}

#[derive(Debug)]
struct Control {
    output: WeakOutput,
    object: ZwlrGammaControlV1,
    /// The `gamma_size` the client was told.
    size: u32,
}

impl GammaControls {
    pub fn new(dh: &DisplayHandle) -> Self {
        dh.create_global::<Limen, ZwlrGammaControlManagerV1, ()>(VERSION, ());
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.controls.len()
    }

    pub fn is_empty(&self) -> bool {
        self.controls.is_empty()
    }
}

/// Why a client's table was not taken.
#[derive(Debug)]
enum TableError {
    /// Not `3 × size` `u16`s: the protocol's `invalid_gamma`.
    WrongSize(String),
    /// Not a file limen reads without blocking, or a read error: `failed`.
    Unreadable(String),
}

/// Reads the client's table: a regular file of exactly `3 × size` `u16`s,
/// read with `pread` from offset 0 (the client's file offset may be
/// anywhere), never mapped.
fn read_table(fd: &OwnedFd, size: u32) -> Result<GammaRamp, TableError> {
    use rustix::fs::FileType;
    let want = u64::from(size) * 6;
    let stat = rustix::fs::fstat(fd).map_err(|e| TableError::Unreadable(format!("fstat: {e}")))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(TableError::Unreadable(
            "the table is not a regular file".into(),
        ));
    }
    let length = u64::try_from(stat.st_size).unwrap_or(0);
    if length != want {
        return Err(TableError::WrongSize(format!(
            "the table has {length} bytes; a gamma size of {size} needs {want}"
        )));
    }
    let mut bytes = vec![0u8; want as usize];
    let mut read = 0;
    while read < bytes.len() {
        match rustix::io::pread(fd, &mut bytes[read..], read as u64) {
            // Shrunk since the fstat.
            Ok(0) => {
                return Err(TableError::WrongSize(format!(
                    "the table ends after {read} of {want} bytes"
                )));
            }
            Ok(n) => read += n,
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(TableError::Unreadable(format!("reading the table: {e}"))),
        }
    }
    GammaRamp::from_ne_bytes(&bytes)
        .ok_or_else(|| TableError::WrongSize(format!("a gamma size of {size} is not a table")))
}

impl Limen {
    /// After every dispatch: a control whose output went, or whose ramp
    /// size is no longer what the client was told, is `failed` (and the
    /// ramp it set goes).
    pub(crate) fn gamma_after_dispatch(&mut self) {
        let mut i = 0;
        while i < self.gamma.controls.len() {
            let c = &self.gamma.controls[i];
            let valid = c.output.upgrade().is_some_and(|output| {
                self.backend.outputs().contains(&output)
                    && self.backend.gamma_size(&output) == Some(c.size)
            });
            if valid {
                i += 1;
            } else {
                self.gamma_fail(i, "its output went or changed");
            }
        }
    }

    /// Sends `failed` to control `i`, forgets it and takes its ramp away.
    fn gamma_fail(&mut self, i: usize, why: &str) {
        let c = self.gamma.controls.remove(i);
        tracing::info!(
            output = c.output.upgrade().map(|o| o.name()),
            "gamma control failed: {why}"
        );
        c.object.failed();
        self.gamma_reset(&c.output);
    }

    /// The output's ramp goes back to none.
    fn gamma_reset(&mut self, output: &WeakOutput) {
        if let Err(e) = self.backend.set_gamma(output, None) {
            tracing::warn!("resetting the gamma ramp: {e:#}");
        }
        self.mark_changed();
    }

    /// The live controls, as JSON for the debug state.
    pub(crate) fn gamma_json(&self) -> serde_json::Value {
        self.gamma
            .controls
            .iter()
            .filter_map(|c| {
                let output = c.output.upgrade()?;
                let ramp = self.backend.gamma_ramp(&output);
                Some(serde_json::json!({
                    "output": output.name(),
                    "size": c.size,
                    "ramp": ramp.is_some(),
                    "black": ramp.is_some_and(|r| r.is_black()),
                }))
            })
            .collect()
    }
}

impl GlobalDispatch<ZwlrGammaControlManagerV1, ()> for Limen {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrGammaControlManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::security::may_see(&client, "zwlr_gamma_control_manager_v1")
    }
}

impl Dispatch<ZwlrGammaControlManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrGammaControlManagerV1,
        request: zwlr_gamma_control_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwlr_gamma_control_manager_v1::Request::GetGammaControl { id, output } => {
                let object = data_init.init(id, ());
                let output: Option<Output> = Output::from_resource(&output);
                let taken = |o: &Output| state.gamma.controls.iter().any(|c| c.output == *o);
                let size = output
                    .as_ref()
                    .filter(|o| !taken(o) && state.backend.outputs().contains(o))
                    .and_then(|o| state.backend.gamma_size(o));
                match (output, size) {
                    (Some(output), Some(size)) => {
                        object.gamma_size(size);
                        state.gamma.controls.push(Control {
                            output: output.downgrade(),
                            object,
                            size,
                        });
                    }
                    _ => object.failed(),
                }
            }
            zwlr_gamma_control_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ZwlrGammaControlV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ZwlrGammaControlV1,
        request: zwlr_gamma_control_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwlr_gamma_control_v1::Request::SetGamma { fd } => {
                // An inert (failed) control: nothing to do.
                let Some(i) = state
                    .gamma
                    .controls
                    .iter()
                    .position(|c| c.object == *resource)
                else {
                    return;
                };
                let size = state.gamma.controls[i].size;
                let ramp = match read_table(&fd, size) {
                    Ok(ramp) => ramp,
                    Err(TableError::WrongSize(why)) => {
                        resource.post_error(zwlr_gamma_control_v1::Error::InvalidGamma, why);
                        return;
                    }
                    Err(TableError::Unreadable(why)) => {
                        state.gamma_fail(i, &why);
                        return;
                    }
                };
                drop(fd);
                if ramp.is_black() {
                    tracing::warn!("a gamma ramp of zeros: the output goes black");
                }
                let output = state.gamma.controls[i].output.clone();
                match state.backend.set_gamma(&output, Some(ramp)) {
                    Ok(()) => state.mark_changed(),
                    Err(e) => state.gamma_fail(i, &format!("{e:#}")),
                }
            }
            zwlr_gamma_control_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &ZwlrGammaControlV1, _: &()) {
        if let Some(i) = state
            .gamma
            .controls
            .iter()
            .position(|c| c.object == *resource)
        {
            let c = state.gamma.controls.remove(i);
            state.gamma_reset(&c.output);
        }
    }
}
