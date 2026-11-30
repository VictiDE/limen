// Parts of this file are adapted from niri (https://github.com/YaLTeR/niri),
// src/backend/tty.rs (GammaProps, set_gamma_for_crtc) at commit 0e0d706c, Copyright (C) the niri authors, GPL-3.0-or-later.
// Modified for VictiDE by The VictiDE authors, 2026-11-30: GAMMA_LUT goes into limen's
// own atomic requests (the next flip or modeset of the output, after a TEST_ONLY of
// the new blob) instead of a separate property set; no CTM fallback.

//! Gamma ramps on KMS (`zwlr_gamma_control_v1`, `crate::protocol::gamma`).
//!
//! How a CRTC takes a ramp ([`mode`]):
//!
//! - **`GAMMA_LUT`** (a blob of `drm_color_lut { red, green, blue,
//!   reserved }`, `GAMMA_LUT_SIZE` entries) where the CRTC has both
//!   properties. The blob is made when the client sets the ramp and checked
//!   at once with a `TEST_ONLY` commit of that property alone, without
//!   `ALLOW_MODESET` (refused: the control `failed`s). It then goes to the
//!   KMS state with the output's next commit: the flip of a frame drawn in
//!   full for it (the output's damage is reset), or its next modeset. Every
//!   modeset writes the output's ramp where it used to write none (the
//!   colour reset of `atomic::build_modeset`, then [`set_gamma_lut`]), so
//!   VT switches, mode changes, DPMS on, resumes and a new GPU device keep
//!   it. The `TEST_ONLY` ladder tests the first rung with it; an output
//!   whose driver takes only a modeset without the colour state has no
//!   ramp size (its control `failed`s). The blob of the previous ramp is
//!   destroyed when the new one is made: the kernel keeps a blob alive
//!   while a CRTC state refers to it.
//! - **Legacy gamma** (`DRM_IOCTL_MODE_SETGAMMA`, the CRTC's
//!   `gamma_size`) only where the CRTC has no `GAMMA_LUT`: set at once
//!   while limen is master, and again at every resume. Without a ramp it is
//!   set to the identity (the legacy call has no "none").
//! - Neither: no ramps (`gamma_size` is `None`).
//!
//! While switched away nothing is committed or tested: a ramp set then is
//! kept and goes out with the resume's modeset.

use std::io;

use smithay::{
    output::{Output, WeakOutput},
    reexports::drm::control::{AtomicCommitFlags, Device as _, crtc},
};

use super::{
    DrmBackend,
    atomic::{AtomicRequest, ObjectId, PropTable},
    kms::{self, Card, object_id},
};
use crate::output::gamma::{GammaRamp, MAX_SIZE};

/// How a CRTC takes a ramp, and its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GammaMode {
    /// The `GAMMA_LUT` property, of `GAMMA_LUT_SIZE` entries.
    Lut { size: u32 },
    /// `DRM_IOCTL_MODE_SETGAMMA`, of the CRTC's gamma size.
    Legacy { size: u32 },
}

impl GammaMode {
    pub fn size(self) -> u32 {
        match self {
            Self::Lut { size } | Self::Legacy { size } => size,
        }
    }
}

/// How `crtc` takes a ramp: `GAMMA_LUT` where it has the property and a
/// usable `GAMMA_LUT_SIZE`, else legacy gamma of `legacy_size` entries
/// (the CRTC's `gamma_size`; 0: none), else not at all.
pub fn mode(table: &PropTable, crtc: ObjectId, legacy_size: u32) -> Option<GammaMode> {
    let usable = |size: u64| (2..=u64::from(MAX_SIZE)).contains(&size);
    match table.value(crtc, "GAMMA_LUT_SIZE") {
        Some(size) if table.has(crtc, "GAMMA_LUT") && usable(size) => {
            Some(GammaMode::Lut { size: size as u32 })
        }
        _ if usable(u64::from(legacy_size)) => Some(GammaMode::Legacy { size: legacy_size }),
        _ => None,
    }
}

/// The `GAMMA_LUT` blob's contents: one `struct drm_color_lut { __u16 red,
/// green, blue, reserved; }` per entry, in the machine's byte order.
pub fn lut_blob_data(ramp: &GammaRamp) -> Vec<u8> {
    let [red, green, blue] = ramp.channels();
    let mut data = Vec::with_capacity(ramp.size() * 8);
    for ((r, g), b) in red.iter().zip(green).zip(blue) {
        for v in [*r, *g, *b, 0] {
            data.extend_from_slice(&v.to_ne_bytes());
        }
    }
    data
}

/// Puts `GAMMA_LUT = blob` (0: none) into `request` unless the CRTC has it
/// already and the request does not change it. Returns whether the request
/// now changes it. Applied after `build_modeset` (whose colour reset sets
/// 0 where the CRTC has anything else) or `build_flip`.
pub fn set_gamma_lut(
    request: &mut AtomicRequest,
    table: &PropTable,
    crtc: ObjectId,
    blob: u64,
) -> bool {
    let current = table.value(crtc, "GAMMA_LUT");
    let after = request.get(crtc, "GAMMA_LUT").or(current);
    if after != Some(blob) {
        request.set_optional(table, crtc, "GAMMA_LUT", blob);
    }
    current.is_some() && request.get(crtc, "GAMMA_LUT").or(current) != current
}

/// `DRM_IOCTL_MODE_CREATEPROPBLOB`: `DRM_IOWR(0xBD, struct
/// drm_mode_create_blob)`, 16 bytes.
const DRM_IOCTL_MODE_CREATEPROPBLOB: libc::c_ulong = 0xC010_64BD;

/// Makes a property blob of `data` (the drm crate's helper takes sized
/// types only).
fn create_blob(card: &Card, data: &[u8]) -> io::Result<u64> {
    use std::os::fd::{AsFd, AsRawFd};
    #[repr(C)]
    struct DrmModeCreateBlob {
        data: u64,
        length: u32,
        blob_id: u32,
    }
    let mut arg = DrmModeCreateBlob {
        data: data.as_ptr() as u64,
        length: u32::try_from(data.len())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?,
        blob_id: 0,
    };
    // SAFETY: the ioctl reads `length` bytes at `data` (which outlives the
    // call) and writes `blob_id` into the struct.
    let r = unsafe {
        libc::ioctl(
            card.as_fd().as_raw_fd(),
            DRM_IOCTL_MODE_CREATEPROPBLOB as _,
            &mut arg as *mut DrmModeCreateBlob,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(arg.blob_id))
}

/// The ramps clients set, per output.
#[derive(Debug, Default)]
pub struct Ramps {
    entries: Vec<Entry>,
}

#[derive(Debug)]
struct Entry {
    output: WeakOutput,
    ramp: GammaRamp,
    /// Its `GAMMA_LUT` blob (0 with legacy gamma).
    blob: u64,
}

impl Ramps {
    fn get(&self, output: &Output) -> Option<&Entry> {
        self.entries.iter().find(|e| e.output == *output)
    }
}

/// The identity of legacy gamma: the legacy call has no "none".
fn legacy_identity(size: u32) -> GammaRamp {
    GammaRamp::identity(size as usize)
}

impl DrmBackend {
    /// How `crtc` takes a ramp (reads the legacy gamma size from the card
    /// only where the CRTC has no `GAMMA_LUT`).
    fn gamma_mode(&self, crtc: crtc::Handle) -> Option<GammaMode> {
        let id = object_id(crtc);
        let legacy = if self.kms.props.has(id, "GAMMA_LUT") {
            0
        } else {
            self.card
                .get_crtc(crtc)
                .map(|c| c.gamma_length())
                .unwrap_or(0)
        };
        mode(&self.kms.props, id, legacy)
    }

    /// The ramp size of `output`: while it is enabled and has a CRTC that
    /// takes ramps, and unless its tested modeset leaves the colour state
    /// alone (the driver refused it).
    pub fn gamma_size(&self, output: &Output) -> Option<u32> {
        let o = self.get(output)?;
        let s = o.surface.as_ref().filter(|_| o.enabled)?;
        if s.modeset_options.is_some_and(|m| !m.reset_color) {
            return None;
        }
        self.gamma_mode(s.crtc).map(GammaMode::size)
    }

    pub fn gamma_ramp(&self, output: &Output) -> Option<GammaRamp> {
        Some(self.gamma.get(output)?.ramp.clone())
    }

    /// Sets (or, with `None`, takes away) `output`'s ramp. A new
    /// `GAMMA_LUT` is tested at once while limen is master; the output
    /// then draws a frame in full, whose flip carries it.
    pub fn set_gamma(
        &mut self,
        output: &WeakOutput,
        ramp: Option<GammaRamp>,
    ) -> anyhow::Result<()> {
        let index = output.upgrade().and_then(|o| self.index(&o));
        let surface = index.and_then(|i| self.outputs[i].surface.as_ref());
        let crtc = surface.map(|s| s.crtc);
        let mode = crtc.and_then(|c| self.gamma_mode(c));
        let Some(ramp) = ramp else {
            if let Some(i) = self.gamma.entries.iter().position(|e| e.output == *output) {
                let entry = self.gamma.entries.remove(i);
                kms::destroy_blob(&self.card, entry.blob);
            }
            if let (Some(crtc), Some(GammaMode::Legacy { size })) = (crtc, mode)
                && self.session_active
            {
                self.set_legacy(crtc, &legacy_identity(size))?;
            }
            if let Some(i) = index {
                self.outputs[i].render_state.reset_damage();
            }
            return Ok(());
        };
        let (Some(i), Some(crtc), Some(mode)) = (index, crtc, mode) else {
            anyhow::bail!("the output takes no gamma ramps");
        };
        anyhow::ensure!(
            self.gamma_size(&self.outputs[i].output) == Some(ramp.size() as u32),
            "a ramp of {} entries does not fit the CRTC's {}",
            ramp.size(),
            mode.size()
        );
        let blob = match mode {
            GammaMode::Lut { .. } => {
                let blob = create_blob(&self.card, &lut_blob_data(&ramp))
                    .map_err(|e| anyhow::anyhow!("creating the GAMMA_LUT blob: {e}"))?;
                if self.session_active
                    && let Err(e) = self.test_gamma_lut(crtc, blob)
                {
                    kms::destroy_blob(&self.card, blob);
                    anyhow::bail!("the driver refuses GAMMA_LUT without a modeset: {e}");
                }
                blob
            }
            GammaMode::Legacy { .. } => {
                if self.session_active {
                    self.set_legacy(crtc, &ramp)?;
                }
                0
            }
        };
        let entry = Entry {
            output: output.clone(),
            ramp,
            blob,
        };
        match self.gamma.entries.iter_mut().find(|e| e.output == *output) {
            Some(old) => {
                kms::destroy_blob(&self.card, std::mem::replace(old, entry).blob);
            }
            None => self.gamma.entries.push(entry),
        }
        self.outputs[i].render_state.reset_damage();
        Ok(())
    }

    /// A `TEST_ONLY` commit of `GAMMA_LUT = blob` alone on `crtc`, without
    /// `ALLOW_MODESET`: whether a flip may carry it.
    fn test_gamma_lut(&self, crtc: crtc::Handle, blob: u64) -> io::Result<()> {
        let mut request = AtomicRequest::default();
        request
            .set(&self.kms.props, object_id(crtc), "GAMMA_LUT", blob)
            .map_err(|e| io::Error::other(e.to_string()))?;
        kms::commit(&self.card, &request, AtomicCommitFlags::TEST_ONLY)
    }

    fn set_legacy(&self, crtc: crtc::Handle, ramp: &GammaRamp) -> anyhow::Result<()> {
        let [r, g, b] = ramp.channels();
        self.card
            .set_gamma(crtc, r, g, b)
            .map_err(|e| anyhow::anyhow!("DRM_IOCTL_MODE_SETGAMMA: {e}"))
    }

    /// The `GAMMA_LUT` output `i`'s commits should give its CRTC (0: none),
    /// or `None` where the CRTC has no `GAMMA_LUT`.
    fn gamma_lut(&self, i: usize) -> Option<(ObjectId, u64)> {
        let o = &self.outputs[i];
        let crtc = object_id(o.surface.as_ref()?.crtc);
        if !self.kms.props.has(crtc, "GAMMA_LUT") {
            return None;
        }
        Some((crtc, self.gamma.get(&o.output).map_or(0, |e| e.blob)))
    }

    /// Adds output `i`'s `GAMMA_LUT` to `request` (a modeset or flip of
    /// its pipe) where `colour` (the tested modeset resets colour state)
    /// and it differs from the CRTC's.
    pub(super) fn add_gamma(&self, i: usize, request: &mut AtomicRequest, colour: bool) {
        if colour && let Some((crtc, blob)) = self.gamma_lut(i) {
            set_gamma_lut(request, &self.kms.props, crtc, blob);
        }
    }

    /// [`Self::add_gamma`] for the output driven through `connector`
    /// (the `TEST_ONLY` ladder, which has the pipe, not the output).
    pub(super) fn add_gamma_for(
        &self,
        connector: ObjectId,
        request: &mut AtomicRequest,
        colour: bool,
    ) {
        if let Some(i) = self.index_of(connector) {
            self.add_gamma(i, request, colour);
        }
    }

    /// Whether output `i`'s `GAMMA_LUT` waits for a commit: direct
    /// scan-out (whose flips do not carry it) waits for a composed frame.
    pub(super) fn gamma_pending(&self, i: usize) -> bool {
        self.gamma_lut(i)
            .is_some_and(|(crtc, blob)| self.kms.props.value(crtc, "GAMMA_LUT") != Some(blob))
    }

    /// At a resume: legacy gamma is set again (another master may have
    /// changed it), to the ramp or the identity.
    pub(super) fn gamma_resume(&self) {
        for o in &self.outputs {
            let Some(s) = o.surface.as_ref() else {
                continue;
            };
            if let Some(GammaMode::Legacy { size }) = self.gamma_mode(s.crtc) {
                let ramp = self
                    .gamma
                    .get(&o.output)
                    .map_or_else(|| legacy_identity(size), |e| e.ramp.clone());
                if let Err(e) = self.set_legacy(s.crtc, &ramp) {
                    tracing::warn!(output = o.name, "restoring the gamma ramp: {e:#}");
                }
            }
        }
    }

    /// Per output: how its CRTC takes ramps, whether a client set one and
    /// whether the KMS state has it (`describe`).
    pub(super) fn gamma_describe(&self) -> serde_json::Value {
        self.outputs
            .iter()
            .enumerate()
            .filter_map(|(i, o)| {
                let s = o.surface.as_ref()?;
                let mode = self.gamma_mode(s.crtc);
                Some(serde_json::json!({
                    "output": o.name,
                    "mode": match mode {
                        Some(GammaMode::Lut { .. }) => "GAMMA_LUT",
                        Some(GammaMode::Legacy { .. }) => "legacy",
                        None => "none",
                    },
                    "size": mode.map(GammaMode::size),
                    "ramp": self.gamma.get(&o.output).is_some(),
                    "pending": self.gamma_pending(i),
                }))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::drm::atomic::{KmsObjects, ModesetOptions, Pipe, PlaneFrame};
    use crate::backend::drm::atomic::{build_flip, build_modeset, build_power_off};

    const CONN: ObjectId = 100;
    const CRTC: ObjectId = 200;
    const CRTC2: ObjectId = 201;
    const PRIMARY: ObjectId = 300;
    const PIPE: Pipe = Pipe {
        connector: CONN,
        crtc: CRTC,
        plane: PRIMARY,
    };

    /// One pipe whose CRTC has `GAMMA_LUT` (set to `lut` now) and
    /// `GAMMA_LUT_SIZE` 1024, and a second CRTC without either.
    fn table(lut: u64) -> (PropTable, KmsObjects) {
        let mut t = PropTable::default();
        let mut id = 1;
        let mut add = |t: &mut PropTable, obj: ObjectId, name: &str, value: u64| {
            t.insert(obj, name, id, value);
            id += 1;
        };
        add(&mut t, CONN, "CRTC_ID", u64::from(CRTC));
        for crtc in [CRTC, CRTC2] {
            add(&mut t, crtc, "ACTIVE", 1);
            add(&mut t, crtc, "MODE_ID", 77);
        }
        add(&mut t, CRTC, "GAMMA_LUT", lut);
        add(&mut t, CRTC, "GAMMA_LUT_SIZE", 1024);
        add(&mut t, CRTC, "DEGAMMA_LUT", 0);
        add(&mut t, CRTC, "CTM", 0);
        for name in [
            "FB_ID",
            "CRTC_ID",
            "SRC_X",
            "SRC_Y",
            "SRC_W",
            "SRC_H",
            "CRTC_X",
            "CRTC_Y",
            "CRTC_W",
            "CRTC_H",
            "IN_FENCE_FD",
        ] {
            add(&mut t, PRIMARY, name, 0);
        }
        let objects = KmsObjects {
            connectors: vec![CONN],
            crtcs: vec![CRTC, CRTC2],
            planes: vec![PRIMARY],
        };
        (t, objects)
    }

    fn modeset(t: &PropTable, objects: &KmsObjects, options: ModesetOptions) -> AtomicRequest {
        let frame = PlaneFrame::full(42, (1920, 1080));
        build_modeset(t, objects, PIPE, &[], 99, &frame, options).unwrap()
    }

    #[test]
    fn the_crtc_says_how_it_takes_ramps() {
        let (t, _) = table(0);
        assert_eq!(mode(&t, CRTC, 256), Some(GammaMode::Lut { size: 1024 }));
        assert_eq!(mode(&t, CRTC2, 256), Some(GammaMode::Legacy { size: 256 }));
        assert_eq!(mode(&t, CRTC2, 0), None);
        // A size of 0 or 1 is no ramp; GAMMA_LUT_SIZE without GAMMA_LUT
        // neither.
        let mut t2 = t.clone();
        t2.insert(CRTC, "GAMMA_LUT_SIZE", 9000, 1);
        assert_eq!(mode(&t2, CRTC, 0), None);
        t2.insert(CRTC2, "GAMMA_LUT_SIZE", 9001, 4096);
        assert_eq!(mode(&t2, CRTC2, 0), None);
    }

    #[test]
    fn blob_entries_are_drm_color_lut() {
        let ramp = GammaRamp::new(vec![1, 2, 3, 4, 5, 6]).unwrap();
        let data = lut_blob_data(&ramp);
        assert_eq!(data.len(), 2 * 8);
        let words: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_ne_bytes(*b))
            .collect();
        // red, green, blue, reserved per entry.
        assert_eq!(words, vec![1, 3, 5, 0, 2, 4, 6, 0]);
    }

    /// The ioctl number is `_IOWR('d', 0xBD, 16)`.
    #[test]
    fn createpropblob_is_the_kernels_ioctl() {
        let iowr: libc::c_ulong = (3 << 30) | (16 << 16) | ((b'd' as libc::c_ulong) << 8) | 0xBD;
        assert_eq!(DRM_IOCTL_MODE_CREATEPROPBLOB, iowr);
    }

    /// The colour reset of a modeset writes the output's ramp, not none;
    /// without a ramp it still clears another master's.
    #[test]
    fn a_modeset_keeps_the_ramp() {
        // Another master left blob 55; limen's ramp is blob 7.
        let (t, objects) = table(55);
        let mut r = modeset(&t, &objects, ModesetOptions::default());
        assert_eq!(r.get(CRTC, "GAMMA_LUT"), Some(0), "the colour reset");
        assert!(set_gamma_lut(&mut r, &t, CRTC, 7));
        assert_eq!(r.get(CRTC, "GAMMA_LUT"), Some(7));
        assert_eq!(r.get(CRTC, "DEGAMMA_LUT"), None, "already none");
        // Our blob is on the CRTC already: the reset's 0 is replaced by it
        // again, which changes nothing.
        let (t, objects) = table(7);
        let mut r = modeset(&t, &objects, ModesetOptions::default());
        assert!(!set_gamma_lut(&mut r, &t, CRTC, 7));
        assert_eq!(r.get(CRTC, "GAMMA_LUT"), Some(7));
        // No ramp: the reset clears another master's.
        let (t, objects) = table(55);
        let mut r = modeset(&t, &objects, ModesetOptions::default());
        assert!(set_gamma_lut(&mut r, &t, CRTC, 0));
        assert_eq!(r.get(CRTC, "GAMMA_LUT"), Some(0));
    }

    /// Applied to the table as the commits go: a VT switch back (another
    /// master changed GAMMA_LUT meanwhile), DPMS off and on, a new mode.
    #[test]
    fn the_ramp_survives_vt_switches_dpms_and_mode_changes() {
        let (mut t, objects) = table(0);
        let ours = 7;
        // The first modeset with a ramp set before it.
        let mut r = modeset(&t, &objects, ModesetOptions::default());
        set_gamma_lut(&mut r, &t, CRTC, ours);
        t.apply(&r);
        assert_eq!(t.value(CRTC, "GAMMA_LUT"), Some(ours));
        // Flips leave it alone.
        let frame = PlaneFrame::full(43, (1920, 1080));
        let mut f = build_flip(&t, PIPE, &frame, None).unwrap();
        assert!(!set_gamma_lut(&mut f, &t, CRTC, ours));
        assert_eq!(f.get(CRTC, "GAMMA_LUT"), None);
        // DPMS off does not touch it; on is a modeset, which keeps it.
        let off = build_power_off(&t, PIPE, None).unwrap();
        assert_eq!(off.get(CRTC, "GAMMA_LUT"), None);
        t.apply(&off);
        let mut on = modeset(&t, &objects, ModesetOptions::default());
        assert!(!set_gamma_lut(&mut on, &t, CRTC, ours));
        assert_ne!(on.get(CRTC, "GAMMA_LUT"), Some(0), "not reset");
        t.apply(&on);
        // Switched away: niri sets its own LUT; the rescan reads it.
        let id = t.get(CRTC, "GAMMA_LUT").unwrap().id;
        t.insert(CRTC, "GAMMA_LUT", id, 99);
        let mut back = modeset(&t, &objects, ModesetOptions::default());
        assert!(set_gamma_lut(&mut back, &t, CRTC, ours));
        assert_eq!(back.get(CRTC, "GAMMA_LUT"), Some(ours));
        t.apply(&back);
        // A new mode (another MODE_ID): still ours.
        let frame = PlaneFrame::full(44, (1280, 720));
        let mut new_mode = build_modeset(
            &t,
            &objects,
            PIPE,
            &[],
            123,
            &frame,
            ModesetOptions::default(),
        )
        .unwrap();
        set_gamma_lut(&mut new_mode, &t, CRTC, ours);
        t.apply(&new_mode);
        assert_eq!(t.value(CRTC, "GAMMA_LUT"), Some(ours));
        // A new ramp between modesets goes with the next flip; the client
        // gone, the next flip clears it.
        let mut f = build_flip(&t, PIPE, &frame, None).unwrap();
        assert!(set_gamma_lut(&mut f, &t, CRTC, 8));
        t.apply(&f);
        let mut f = build_flip(&t, PIPE, &frame, None).unwrap();
        assert!(set_gamma_lut(&mut f, &t, CRTC, 0));
        assert_eq!(f.get(CRTC, "GAMMA_LUT"), Some(0));
        let touched: std::collections::BTreeSet<ObjectId> =
            f.entries.keys().map(|(o, _)| *o).collect();
        assert_eq!(touched, [CRTC, PRIMARY].into_iter().collect());
    }

    /// Power (`output::power`, `session::OutputMachine`) with a ramp: the
    /// power-off commit leaves `GAMMA_LUT` alone and the output keeps its
    /// ramp size; the power-on modeset carries the ramp, also one set while
    /// the output was dark, and also when power comes back before the
    /// power-off commit was made.
    #[test]
    fn power_off_and_on_keep_the_ramp() {
        use crate::backend::drm::session::OutputMachine;
        const CURSOR: ObjectId = 301;
        let (mut t, objects) = table(0);
        // A cursor plane in use: the power-off commit turns it off too.
        t.insert(CURSOR, "FB_ID", 900, 5);
        t.insert(CURSOR, "CRTC_ID", 901, u64::from(CRTC));
        let ours = 7;
        let mut m = OutputMachine::new(true, true);
        // Running with the ramp.
        assert!(m.needs_modeset);
        let mut r = modeset(&t, &objects, ModesetOptions::default());
        set_gamma_lut(&mut r, &t, CRTC, ours);
        t.apply(&r);
        m.begin_frame();
        m.committed();
        assert!(m.flip_done());
        // Off: one commit, ACTIVE 0, the planes off, GAMMA_LUT untouched.
        m.set_power(false);
        assert!(m.should_power_off() && !m.should_render());
        let off = build_power_off(&t, PIPE, Some(CURSOR)).unwrap();
        assert_eq!(off.get(CRTC, "GAMMA_LUT"), None);
        assert_eq!(off.get(CURSOR, "FB_ID"), Some(0));
        t.apply(&off);
        m.powered_off();
        assert_eq!(t.value(CRTC, "ACTIVE"), Some(0));
        assert_eq!(t.value(CRTC, "GAMMA_LUT"), Some(ours));
        // The ramp size does not depend on ACTIVE: the control lives on.
        assert_eq!(mode(&t, CRTC, 0), Some(GammaMode::Lut { size: 1024 }));
        // A new ramp while dark (blob 8): nothing is committed for it now.
        let newer = 8;
        assert!(!m.should_render());
        // On: a modeset, which writes the newer ramp and lights the CRTC.
        m.set_power(true);
        assert!(m.needs_modeset && m.should_render());
        let mut on = modeset(&t, &objects, ModesetOptions::default());
        assert!(set_gamma_lut(&mut on, &t, CRTC, newer));
        assert_eq!(on.get(CRTC, "GAMMA_LUT"), Some(newer));
        t.apply(&on);
        m.begin_frame();
        m.committed();
        assert_eq!(t.value(CRTC, "ACTIVE"), Some(1));
        assert_eq!(t.value(CRTC, "GAMMA_LUT"), Some(newer));
        assert!(m.flip_done());
        // Off and on again before the power-off commit was made (a flip in
        // flight held it back): still a modeset, still the ramp.
        m.begin_frame();
        m.committed();
        m.set_power(false);
        assert!(!m.should_power_off(), "a flip is in flight");
        m.set_power(true);
        assert!(!m.power_off_due && m.needs_modeset);
        assert!(m.flip_done());
        let mut on = modeset(&t, &objects, ModesetOptions::default());
        assert!(!set_gamma_lut(&mut on, &t, CRTC, newer));
        assert_eq!(on.get(CRTC, "GAMMA_LUT"), Some(newer), "not reset to 0");
        t.apply(&on);
        assert_eq!(t.value(CRTC, "GAMMA_LUT"), Some(newer));
    }

    /// A CRTC without GAMMA_LUT gets nothing written (legacy gamma, or no
    /// ramps at all).
    #[test]
    fn no_gamma_lut_no_entry() {
        let (t, _) = table(0);
        let mut r = AtomicRequest::default();
        assert!(!set_gamma_lut(&mut r, &t, CRTC2, 7));
        assert!(r.is_empty());
    }
}
