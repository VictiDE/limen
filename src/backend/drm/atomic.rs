//! Atomic KMS requests, built from a property table.
//!
//! KMS objects (connectors, CRTCs, planes) have properties found by name;
//! an atomic commit is a list of (object, property, value). The builders
//! here are pure: they read a [`PropTable`] (read from the device, or made
//! up in tests) and produce an [`AtomicRequest`], which `kms.rs` turns into
//! the ioctl.
//!
//! Only the one primary plane per CRTC is driven. Every output has its own
//! pipe and its own requests: a modeset or a flip touches one CRTC. A
//! modeset also turns off everything limen does not drive: other CRTCs,
//! other connectors and every other plane (the previous DRM master's cursor
//! plane, say), so nothing stale stays on screen; the pipes of limen's other
//! outputs are spared (`others`).

use std::collections::{BTreeMap, HashMap};

pub type ObjectId = u32;

/// `DRM_MODE_ROTATE_0`.
pub const ROTATE_0: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prop {
    pub id: u32,
    /// The value when the table was read.
    pub value: u64,
}

/// Properties of every KMS object, by name.
#[derive(Debug, Clone, Default)]
pub struct PropTable {
    objects: HashMap<ObjectId, HashMap<String, Prop>>,
}

impl PropTable {
    pub fn insert(&mut self, object: ObjectId, name: &str, id: u32, value: u64) {
        self.objects
            .entry(object)
            .or_default()
            .insert(name.to_string(), Prop { id, value });
    }

    pub fn get(&self, object: ObjectId, name: &str) -> Option<Prop> {
        self.objects.get(&object)?.get(name).copied()
    }

    pub fn has(&self, object: ObjectId, name: &str) -> bool {
        self.get(object, name).is_some()
    }

    pub fn value(&self, object: ObjectId, name: &str) -> Option<u64> {
        self.get(object, name).map(|p| p.value)
    }

    /// Property names of an object, sorted.
    pub fn names(&self, object: ObjectId) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .objects
            .get(&object)
            .map(|m| m.keys().map(String::as_str).collect())
            .unwrap_or_default();
        names.sort_unstable();
        names
    }

    /// Updates the remembered values after a successful commit, so the next
    /// modeset sees the state as it now is.
    pub fn apply(&mut self, request: &AtomicRequest) {
        for (&(object, prop), &value) in &request.entries {
            if let Some(props) = self.objects.get_mut(&object) {
                for p in props.values_mut() {
                    if p.id == prop {
                        p.value = value;
                    }
                }
            }
        }
    }
}

/// A property the request needs is missing on the object.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("KMS object {object} has no property {name:?}")]
pub struct MissingProperty {
    pub object: ObjectId,
    pub name: &'static str,
}

/// One atomic request: values by (object, property id). Setting the same
/// property twice keeps the last value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AtomicRequest {
    pub entries: BTreeMap<(ObjectId, u32), u64>,
    /// (object, name) of every entry, for logs and tests.
    names: BTreeMap<(ObjectId, &'static str), u64>,
}

impl AtomicRequest {
    /// Sets a property that must exist.
    pub fn set(
        &mut self,
        table: &PropTable,
        object: ObjectId,
        name: &'static str,
        value: u64,
    ) -> Result<(), MissingProperty> {
        let prop = table
            .get(object, name)
            .ok_or(MissingProperty { object, name })?;
        self.entries.insert((object, prop.id), value);
        self.names.insert((object, name), value);
        Ok(())
    }

    /// Sets a property if the object has it. Returns whether it did.
    pub fn set_optional(
        &mut self,
        table: &PropTable,
        object: ObjectId,
        name: &'static str,
        value: u64,
    ) -> bool {
        self.set(table, object, name, value).is_ok()
    }

    /// The value this request gives a property, by name.
    pub fn get(&self, object: ObjectId, name: &str) -> Option<u64> {
        self.names
            .iter()
            .find(|((o, n), _)| *o == object && *n == name)
            .map(|(_, v)| *v)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Leaves `object` out of the request (another output's cursor plane
    /// that a modeset turned off: `cursor::spare_cursor_planes`).
    pub fn remove_object(&mut self, object: ObjectId) {
        self.entries.retain(|(o, _), _| *o != object);
        self.names.retain(|(o, _), _| *o != object);
    }

    /// Adds `other`'s entries; where both set a property, `other`'s value.
    pub fn merge(&mut self, other: &AtomicRequest) {
        self.entries
            .extend(other.entries.iter().map(|(k, v)| (*k, *v)));
        self.names.extend(other.names.iter().map(|(k, v)| (*k, *v)));
    }

    /// `object.NAME=value ...`, for logs.
    pub fn describe(&self) -> String {
        self.names
            .iter()
            .map(|((o, n), v)| format!("{o}.{n}={v}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Every KMS object of the device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KmsObjects {
    pub connectors: Vec<ObjectId>,
    pub crtcs: Vec<ObjectId>,
    pub planes: Vec<ObjectId>,
}

/// What one output uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pipe {
    pub connector: ObjectId,
    pub crtc: ObjectId,
    pub plane: ObjectId,
}

/// The primary plane's picture for one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneFrame {
    pub fb: u32,
    /// Size of the framebuffer (the source rectangle).
    pub src: (u32, u32),
    /// Where it goes on the CRTC.
    pub dst: (i32, i32, u32, u32),
    /// A sync file the plane waits for before scanning out the buffer.
    pub in_fence: Option<i32>,
}

impl PlaneFrame {
    /// The whole buffer over the whole mode.
    pub fn full(fb: u32, size: (u32, u32)) -> Self {
        Self {
            fb,
            src: size,
            dst: (0, 0, size.0, size.1),
            in_fence: None,
        }
    }
}

/// Options of a modeset; the commit ladder in `kms.rs` retries without the
/// optional parts if the driver refuses them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModesetOptions {
    /// Reset colour state a previous master may have left: gamma and
    /// degamma LUTs, colour matrix, HDR metadata, colorspace, plane rotation
    /// and alpha.
    pub reset_color: bool,
    /// Turn off the CRTCs, connectors and planes limen does not drive (the
    /// other outputs' pipes are spared).
    pub disable_others: bool,
    /// `VRR_ENABLED` on the CRTC, if it has it. `None` leaves it as it is.
    pub vrr: Option<bool>,
    /// The CRTC already drives the connector in this mode (another master
    /// left it so, `handover::adoptable`): leave `MODE_ID`, `ACTIVE` and the
    /// connector's `CRTC_ID` as they are, so that the commit needs no
    /// modeset.
    pub keep_mode: bool,
}

impl Default for ModesetOptions {
    fn default() -> Self {
        Self {
            reset_color: true,
            disable_others: true,
            vrr: Some(false),
            keep_mode: false,
        }
    }
}

fn set_plane(
    request: &mut AtomicRequest,
    table: &PropTable,
    plane: ObjectId,
    crtc: ObjectId,
    frame: &PlaneFrame,
) -> Result<(), MissingProperty> {
    request.set(table, plane, "FB_ID", u64::from(frame.fb))?;
    request.set(table, plane, "CRTC_ID", u64::from(crtc))?;
    // Source in 16.16 fixed point.
    request.set(table, plane, "SRC_X", 0)?;
    request.set(table, plane, "SRC_Y", 0)?;
    request.set(table, plane, "SRC_W", u64::from(frame.src.0) << 16)?;
    request.set(table, plane, "SRC_H", u64::from(frame.src.1) << 16)?;
    // CRTC_X/Y are signed; the kernel takes the low 32 bits.
    request.set(table, plane, "CRTC_X", frame.dst.0 as u32 as u64)?;
    request.set(table, plane, "CRTC_Y", frame.dst.1 as u32 as u64)?;
    request.set(table, plane, "CRTC_W", u64::from(frame.dst.2))?;
    request.set(table, plane, "CRTC_H", u64::from(frame.dst.3))?;
    if let Some(fd) = frame.in_fence {
        request.set(table, plane, "IN_FENCE_FD", fd as u32 as u64)?;
    }
    Ok(())
}

fn disable_plane(
    request: &mut AtomicRequest,
    table: &PropTable,
    plane: ObjectId,
) -> Result<(), MissingProperty> {
    request.set(table, plane, "FB_ID", 0)?;
    request.set(table, plane, "CRTC_ID", 0)
}

/// Whether a plane is attached to anything now.
fn plane_in_use(table: &PropTable, plane: ObjectId) -> bool {
    table.value(plane, "FB_ID").unwrap_or(0) != 0 || table.value(plane, "CRTC_ID").unwrap_or(0) != 0
}

/// A full modeset: `pipe` shows `frame` in the mode `mode_blob`.
///
/// `others` are the pipes of limen's other outputs. With
/// `disable_others`, everything else is turned off, but their connectors,
/// CRTCs and primary planes are left as they are, so a modeset of one
/// output does not black out the others. Only where one of their
/// connectors or planes sits on this pipe's CRTC (state another master
/// left, seen after a VT switch) is it detached: a CRTC drives one
/// connector and one primary plane here, and that output's own modeset
/// puts it back where it belongs.
pub fn build_modeset(
    table: &PropTable,
    objects: &KmsObjects,
    pipe: Pipe,
    others: &[Pipe],
    mode_blob: u64,
    frame: &PlaneFrame,
    options: ModesetOptions,
) -> Result<AtomicRequest, MissingProperty> {
    let mut request = AtomicRequest::default();
    let ours = u64::from(pipe.crtc);

    if options.disable_others {
        for &connector in &objects.connectors {
            let on = table.value(connector, "CRTC_ID").unwrap_or(0);
            if connector == pipe.connector || on == 0 {
                continue;
            }
            let spared = others.iter().any(|p| p.connector == connector);
            if !spared || on == ours {
                request.set(table, connector, "CRTC_ID", 0)?;
            }
        }
        for &crtc in &objects.crtcs {
            if crtc == pipe.crtc || others.iter().any(|p| p.crtc == crtc) {
                continue;
            }
            if table.value(crtc, "ACTIVE").unwrap_or(0) != 0 {
                request.set(table, crtc, "ACTIVE", 0)?;
            }
            if table.value(crtc, "MODE_ID").unwrap_or(0) != 0 {
                request.set(table, crtc, "MODE_ID", 0)?;
            }
        }
        for &plane in &objects.planes {
            if plane == pipe.plane || !plane_in_use(table, plane) {
                continue;
            }
            let spared = others.iter().any(|p| p.plane == plane);
            if !spared || table.value(plane, "CRTC_ID") == Some(ours) {
                disable_plane(&mut request, table, plane)?;
            }
        }
    }

    if !options.keep_mode {
        request.set(table, pipe.connector, "CRTC_ID", u64::from(pipe.crtc))?;
        request.set(table, pipe.crtc, "MODE_ID", mode_blob)?;
        request.set(table, pipe.crtc, "ACTIVE", 1)?;
    }
    if let Some(vrr) = options.vrr {
        request.set_optional(table, pipe.crtc, "VRR_ENABLED", u64::from(vrr));
    }
    set_plane(&mut request, table, pipe.plane, pipe.crtc, frame)?;

    if options.reset_color {
        // Blob properties: 0 is "none" (identity).
        for name in ["GAMMA_LUT", "DEGAMMA_LUT", "CTM"] {
            if table.value(pipe.crtc, name).unwrap_or(0) != 0 {
                request.set(table, pipe.crtc, name, 0)?;
            }
        }
        if table
            .value(pipe.connector, "HDR_OUTPUT_METADATA")
            .unwrap_or(0)
            != 0
        {
            request.set(table, pipe.connector, "HDR_OUTPUT_METADATA", 0)?;
        }
        // Colorspace enum: 0 is "Default".
        if table.value(pipe.connector, "Colorspace").unwrap_or(0) != 0 {
            request.set(table, pipe.connector, "Colorspace", 0)?;
        }
        if table
            .value(pipe.plane, "rotation")
            .is_some_and(|r| r != ROTATE_0)
        {
            request.set(table, pipe.plane, "rotation", ROTATE_0)?;
        }
        if table
            .value(pipe.plane, "alpha")
            .is_some_and(|a| a != 0xffff)
        {
            request.set(table, pipe.plane, "alpha", 0xffff)?;
        }
    }
    Ok(request)
}

/// A page flip: the plane shows another framebuffer, nothing else changes,
/// except `VRR_ENABLED` on the CRTC when `vrr` asks for a value it does
/// not have (variable refresh turned on or off between modesets; the
/// property needs no modeset).
pub fn build_flip(
    table: &PropTable,
    pipe: Pipe,
    frame: &PlaneFrame,
    vrr: Option<bool>,
) -> Result<AtomicRequest, MissingProperty> {
    let mut request = AtomicRequest::default();
    set_plane(&mut request, table, pipe.plane, pipe.crtc, frame)?;
    if let Some(vrr) = vrr
        && table
            .value(pipe.crtc, "VRR_ENABLED")
            .is_some_and(|v| v != u64::from(vrr))
    {
        request.set(table, pipe.crtc, "VRR_ENABLED", u64::from(vrr))?;
    }
    Ok(request)
}

/// Power off (DPMS off): the CRTC goes inactive and its plane is detached;
/// the mode and the connector's routing stay, so power on is a modeset
/// with the same mode.
/// `cursor`: the CRTC's cursor plane, detached too while it is attached
/// (`--drm-cursor-plane`): a CRTC turned off with a plane still on it is
/// refused by the kernel.
pub fn build_power_off(
    table: &PropTable,
    pipe: Pipe,
    cursor: Option<ObjectId>,
) -> Result<AtomicRequest, MissingProperty> {
    let mut request = AtomicRequest::default();
    request.set(table, pipe.crtc, "ACTIVE", 0)?;
    disable_plane(&mut request, table, pipe.plane)?;
    detach_cursor(&mut request, table, cursor)?;
    Ok(request)
}

/// Detaches `cursor` if it is attached to anything.
fn detach_cursor(
    request: &mut AtomicRequest,
    table: &PropTable,
    cursor: Option<ObjectId>,
) -> Result<(), MissingProperty> {
    match cursor {
        Some(plane) if plane_in_use(table, plane) => disable_plane(request, table, plane),
        _ => Ok(()),
    }
}

/// Turns the pipe off completely (its connector went away, or limen exits
/// driving it no more).
/// `cursor` as for [`build_power_off`].
pub fn build_disable(
    table: &PropTable,
    pipe: Pipe,
    cursor: Option<ObjectId>,
) -> Result<AtomicRequest, MissingProperty> {
    let mut request = AtomicRequest::default();
    request.set(table, pipe.connector, "CRTC_ID", 0)?;
    request.set(table, pipe.crtc, "ACTIVE", 0)?;
    request.set(table, pipe.crtc, "MODE_ID", 0)?;
    disable_plane(&mut request, table, pipe.plane)?;
    detach_cursor(&mut request, table, cursor)?;
    Ok(request)
}

/// The flags of a modeset commit: blocking no more than a flip does
/// (a blocking modeset held every other output's frames back
/// for its vblank); its completion comes as a page-flip event, as a flip's.
pub fn modeset_flags() -> smithay::reexports::drm::control::AtomicCommitFlags {
    use smithay::reexports::drm::control::AtomicCommitFlags as F;
    F::ALLOW_MODESET | F::NONBLOCK | F::PAGE_FLIP_EVENT
}

#[cfg(test)]
mod tests {
    #[test]
    fn modesets_do_not_block_the_loop() {
        use smithay::reexports::drm::control::AtomicCommitFlags as F;
        let flags = super::modeset_flags();
        assert!(flags.contains(F::NONBLOCK | F::PAGE_FLIP_EVENT | F::ALLOW_MODESET));
        assert!(!flags.contains(F::TEST_ONLY));
    }

    use super::*;

    const CONN: ObjectId = 100;
    const CONN2: ObjectId = 101;
    const CONN3: ObjectId = 102;
    const CRTC: ObjectId = 200;
    const CRTC2: ObjectId = 201;
    const CRTC3: ObjectId = 202;
    const PRIMARY: ObjectId = 300;
    const CURSOR: ObjectId = 301;
    const PRIMARY2: ObjectId = 302;
    const PRIMARY3: ObjectId = 303;
    const CURSOR2: ObjectId = 304;

    /// A device with three connectors and three CRTCs, as another
    /// compositor left it: CONN2 on CRTC (our CRTC), CONN3 on CRTC3, all
    /// CRTCs active, a cursor plane on our CRTC and one on CRTC2, a gamma
    /// LUT, a rotated primary plane.
    fn table() -> (PropTable, KmsObjects) {
        let mut t = PropTable::default();
        let mut id = 1;
        let mut add = |t: &mut PropTable, obj: ObjectId, name: &str, value: u64| {
            t.insert(obj, name, id, value);
            id += 1;
        };
        for (conn, crtc) in [(CONN, 0), (CONN2, CRTC), (CONN3, CRTC3)] {
            add(&mut t, conn, "CRTC_ID", u64::from(crtc));
            add(&mut t, conn, "DPMS", 0);
            add(&mut t, conn, "HDR_OUTPUT_METADATA", 0);
        }
        for (crtc, active) in [(CRTC, 1), (CRTC2, 1), (CRTC3, 1)] {
            add(&mut t, crtc, "ACTIVE", active);
            add(&mut t, crtc, "MODE_ID", 77);
            add(&mut t, crtc, "VRR_ENABLED", 0);
            add(&mut t, crtc, "GAMMA_LUT", if crtc == CRTC { 55 } else { 0 });
        }
        for (plane, crtc, fb) in [
            (PRIMARY, CRTC, 9u64),
            (CURSOR, CRTC, 10),
            (PRIMARY2, CRTC2, 11),
            (PRIMARY3, CRTC3, 12),
            (CURSOR2, CRTC2, 13),
        ] {
            for name in [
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
                add(&mut t, plane, name, 0);
            }
            add(&mut t, plane, "FB_ID", fb);
            add(&mut t, plane, "CRTC_ID", u64::from(crtc));
            add(&mut t, plane, "type", 1);
        }
        add(&mut t, PRIMARY, "rotation", 4);
        let objects = KmsObjects {
            connectors: vec![CONN, CONN2, CONN3],
            crtcs: vec![CRTC, CRTC2, CRTC3],
            planes: vec![PRIMARY, CURSOR, PRIMARY2, PRIMARY3, CURSOR2],
        };
        (t, objects)
    }

    const PIPE: Pipe = Pipe {
        connector: CONN,
        crtc: CRTC,
        plane: PRIMARY,
    };
    const PIPE2: Pipe = Pipe {
        connector: CONN2,
        crtc: CRTC2,
        plane: PRIMARY2,
    };
    const PIPE3: Pipe = Pipe {
        connector: CONN3,
        crtc: CRTC3,
        plane: PRIMARY3,
    };

    #[test]
    fn modeset_drives_the_pipe_and_clears_the_rest() {
        let (t, objects) = table();
        let frame = PlaneFrame::full(42, (1920, 1080));
        let r = build_modeset(
            &t,
            &objects,
            PIPE,
            &[],
            99,
            &frame,
            ModesetOptions::default(),
        )
        .unwrap();

        assert_eq!(r.get(CONN, "CRTC_ID"), Some(u64::from(CRTC)));
        assert_eq!(r.get(CRTC, "MODE_ID"), Some(99));
        assert_eq!(r.get(CRTC, "ACTIVE"), Some(1));
        assert_eq!(r.get(CRTC, "VRR_ENABLED"), Some(0));
        assert_eq!(r.get(PRIMARY, "FB_ID"), Some(42));
        assert_eq!(r.get(PRIMARY, "CRTC_ID"), Some(u64::from(CRTC)));
        assert_eq!(r.get(PRIMARY, "SRC_W"), Some(1920 << 16));
        assert_eq!(r.get(PRIMARY, "SRC_H"), Some(1080 << 16));
        assert_eq!(r.get(PRIMARY, "CRTC_W"), Some(1920));
        assert_eq!(r.get(PRIMARY, "CRTC_H"), Some(1080));
        assert_eq!(r.get(PRIMARY, "IN_FENCE_FD"), None);

        // The other connector was on our CRTC; the other CRTCs were active.
        assert_eq!(r.get(CONN2, "CRTC_ID"), Some(0));
        assert_eq!(r.get(CONN3, "CRTC_ID"), Some(0));
        for crtc in [CRTC2, CRTC3] {
            assert_eq!(r.get(crtc, "ACTIVE"), Some(0));
            assert_eq!(r.get(crtc, "MODE_ID"), Some(0));
        }
        // Every other plane is off.
        for plane in [CURSOR, PRIMARY2, PRIMARY3, CURSOR2] {
            assert_eq!(r.get(plane, "FB_ID"), Some(0));
            assert_eq!(r.get(plane, "CRTC_ID"), Some(0));
        }
        // Colour state reset.
        assert_eq!(r.get(CRTC, "GAMMA_LUT"), Some(0));
        assert_eq!(r.get(CRTC2, "GAMMA_LUT"), None, "only on our CRTC");
        assert_eq!(r.get(PRIMARY, "rotation"), Some(ROTATE_0));
        assert_eq!(
            r.get(CONN, "HDR_OUTPUT_METADATA"),
            None,
            "already zero: not written"
        );
    }

    #[test]
    fn modeset_spares_the_other_outputs() {
        let (mut t, objects) = table();
        // limen drives CONN3 on CRTC3 already (as the table has it).
        let frame = PlaneFrame::full(42, (1920, 1080));
        let r = build_modeset(
            &t,
            &objects,
            PIPE,
            &[PIPE3],
            99,
            &frame,
            ModesetOptions::default(),
        )
        .unwrap();
        for (object, name) in [
            (CONN3, "CRTC_ID"),
            (CRTC3, "ACTIVE"),
            (CRTC3, "MODE_ID"),
            (CRTC3, "VRR_ENABLED"),
            (PRIMARY3, "FB_ID"),
            (PRIMARY3, "CRTC_ID"),
        ] {
            assert_eq!(r.get(object, name), None, "{object}.{name} touched");
        }
        // What limen does not drive still goes off.
        assert_eq!(r.get(CONN2, "CRTC_ID"), Some(0));
        assert_eq!(r.get(CRTC2, "ACTIVE"), Some(0));
        assert_eq!(r.get(PRIMARY2, "FB_ID"), Some(0));
        assert_eq!(r.get(CURSOR, "FB_ID"), Some(0));
        assert_eq!(r.get(CURSOR2, "FB_ID"), Some(0));
        assert_eq!(r.get(CONN, "CRTC_ID"), Some(u64::from(CRTC)));
        // Applied: the next modeset of the other output spares this one.
        t.apply(&r);
        let r = build_modeset(
            &t,
            &objects,
            PIPE3,
            &[PIPE],
            98,
            &frame,
            ModesetOptions::default(),
        )
        .unwrap();
        let touched: std::collections::BTreeSet<ObjectId> =
            r.entries.keys().map(|(o, _)| *o).collect();
        assert_eq!(
            touched,
            [CONN3, CRTC3, PRIMARY3].into_iter().collect(),
            "{}",
            r.describe()
        );
    }

    #[test]
    fn another_output_left_on_our_crtc_is_detached() {
        // After a VT switch: CONN2, which limen drives on CRTC2, sits on
        // our CRTC (the table's state). Its CRTC and plane stay; the
        // connector is detached so that our CRTC drives one connector.
        let (mut t, objects) = table();
        let frame = PlaneFrame::full(42, (1920, 1080));
        let r = build_modeset(
            &t,
            &objects,
            PIPE,
            &[PIPE2, PIPE3],
            99,
            &frame,
            ModesetOptions::default(),
        )
        .unwrap();
        assert_eq!(r.get(CONN2, "CRTC_ID"), Some(0));
        assert_eq!(r.get(CRTC2, "ACTIVE"), None);
        assert_eq!(r.get(PRIMARY2, "FB_ID"), None);
        assert_eq!(r.get(CONN3, "CRTC_ID"), None);
        // Its primary plane on our CRTC: detached too.
        t.insert(PRIMARY2, "CRTC_ID", 9000, u64::from(CRTC));
        let r = build_modeset(
            &t,
            &objects,
            PIPE,
            &[PIPE2],
            99,
            &frame,
            ModesetOptions::default(),
        )
        .unwrap();
        assert_eq!(r.get(PRIMARY2, "CRTC_ID"), Some(0));
        // ...but not without disable_others (the last rung of the ladder).
        let options = ModesetOptions {
            disable_others: false,
            ..ModesetOptions::default()
        };
        let r = build_modeset(&t, &objects, PIPE, &[PIPE2], 99, &frame, options).unwrap();
        assert_eq!(r.get(PRIMARY2, "CRTC_ID"), None);
        assert_eq!(r.get(CONN2, "CRTC_ID"), None);
    }

    #[test]
    fn flips_touch_one_crtc_and_change_vrr_when_asked() {
        let (t, _) = table();
        let frame = PlaneFrame::full(43, (1920, 1080));
        // VRR_ENABLED is 0: asking for off changes nothing.
        let r = build_flip(&t, PIPE2, &frame, Some(false)).unwrap();
        assert!(r.entries.keys().all(|(o, _)| *o == PRIMARY2));
        let r = build_flip(&t, PIPE2, &frame, Some(true)).unwrap();
        assert_eq!(r.get(CRTC2, "VRR_ENABLED"), Some(1));
        assert_eq!(r.get(CRTC, "VRR_ENABLED"), None);
        let touched: std::collections::BTreeSet<ObjectId> =
            r.entries.keys().map(|(o, _)| *o).collect();
        assert_eq!(touched, [CRTC2, PRIMARY2].into_iter().collect());
        // A CRTC without the property: nothing to set.
        let mut stripped = PropTable::default();
        for name in t.names(PRIMARY2) {
            let p = t.get(PRIMARY2, name).unwrap();
            stripped.insert(PRIMARY2, name, p.id, p.value);
        }
        let r = build_flip(&stripped, PIPE2, &frame, Some(true)).unwrap();
        assert!(r.entries.keys().all(|(o, _)| *o == PRIMARY2));
    }

    #[test]
    fn minimal_modeset_touches_only_the_pipe() {
        let (t, objects) = table();
        let frame = PlaneFrame::full(42, (1920, 1080));
        let options = ModesetOptions {
            reset_color: false,
            disable_others: false,
            vrr: None,
            keep_mode: false,
        };
        let r = build_modeset(&t, &objects, PIPE, &[], 99, &frame, options).unwrap();
        let objects_touched: std::collections::BTreeSet<ObjectId> =
            r.entries.keys().map(|(o, _)| *o).collect();
        assert_eq!(objects_touched, [CONN, CRTC, PRIMARY].into_iter().collect());
        assert_eq!(r.get(CRTC, "VRR_ENABLED"), None);
        assert_eq!(r.get(PRIMARY, "rotation"), None);
    }

    #[test]
    fn flip_sets_the_framebuffer_and_fence() {
        let (t, _) = table();
        let mut frame = PlaneFrame::full(43, (1920, 1080));
        frame.in_fence = Some(17);
        let r = build_flip(&t, PIPE, &frame, None).unwrap();
        assert_eq!(r.get(PRIMARY, "FB_ID"), Some(43));
        assert_eq!(r.get(PRIMARY, "IN_FENCE_FD"), Some(17));
        assert!(r.entries.keys().all(|(o, _)| *o == PRIMARY));
    }

    #[test]
    fn missing_properties_are_reported() {
        let (mut t, objects) = table();
        let mut frame = PlaneFrame::full(43, (1920, 1080));
        frame.in_fence = Some(17);
        // A plane without IN_FENCE_FD: the caller falls back to a CPU wait.
        let mut stripped = PropTable::default();
        for name in t.names(PRIMARY) {
            if name != "IN_FENCE_FD" {
                let p = t.get(PRIMARY, name).unwrap();
                stripped.insert(PRIMARY, name, p.id, p.value);
            }
        }
        assert_eq!(
            build_flip(&stripped, PIPE, &frame, None),
            Err(MissingProperty {
                object: PRIMARY,
                name: "IN_FENCE_FD"
            })
        );
        // A CRTC without VRR_ENABLED is fine.
        t.objects.get_mut(&CRTC).unwrap().remove("VRR_ENABLED");
        let r = build_modeset(
            &t,
            &objects,
            PIPE,
            &[],
            1,
            &PlaneFrame::full(1, (8, 8)),
            ModesetOptions::default(),
        )
        .unwrap();
        assert_eq!(r.get(CRTC, "VRR_ENABLED"), None);
    }

    #[test]
    fn power_off_and_disable() {
        let (t, _) = table();
        let r = build_power_off(&t, PIPE, None).unwrap();
        assert_eq!(r.get(CRTC, "ACTIVE"), Some(0));
        assert_eq!(r.get(CRTC, "MODE_ID"), None, "the mode stays");
        assert_eq!(r.get(PRIMARY, "FB_ID"), Some(0));
        let r = build_disable(&t, PIPE, None).unwrap();
        assert_eq!(r.get(CONN, "CRTC_ID"), Some(0));
        assert_eq!(r.get(CRTC, "MODE_ID"), Some(0));
        assert_eq!(r.get(PRIMARY, "CRTC_ID"), Some(0));
    }

    #[test]
    fn turning_a_pipe_off_detaches_its_cursor_plane() {
        // `--drm-cursor-plane`: the cursor is on the CRTC (as the table has
        // it). Turning the CRTC off with it still attached is refused by
        // the kernel.
        let (mut t, _) = table();
        for r in [
            build_power_off(&t, PIPE, Some(CURSOR)).unwrap(),
            build_disable(&t, PIPE, Some(CURSOR)).unwrap(),
        ] {
            assert_eq!(r.get(CURSOR, "FB_ID"), Some(0));
            assert_eq!(r.get(CURSOR, "CRTC_ID"), Some(0));
            assert_eq!(r.get(CRTC, "ACTIVE"), Some(0));
        }
        // One not attached is left alone.
        for name in ["FB_ID", "CRTC_ID"] {
            let id = t.get(CURSOR, name).unwrap().id;
            t.insert(CURSOR, name, id, 0);
        }
        let r = build_power_off(&t, PIPE, Some(CURSOR)).unwrap();
        assert_eq!(r.get(CURSOR, "FB_ID"), None);
    }

    #[test]
    fn negative_positions_and_applying_a_request() {
        let (mut t, objects) = table();
        let mut frame = PlaneFrame::full(42, (100, 100));
        frame.dst = (-10, -20, 100, 100);
        let r = build_flip(&t, PIPE, &frame, None).unwrap();
        assert_eq!(r.get(PRIMARY, "CRTC_X"), Some(0xffff_fff6));
        assert_eq!(r.get(PRIMARY, "CRTC_Y"), Some(0xffff_ffec));

        let r = build_modeset(
            &t,
            &objects,
            PIPE,
            &[],
            99,
            &frame,
            ModesetOptions::default(),
        )
        .unwrap();
        t.apply(&r);
        assert_eq!(t.value(CRTC2, "ACTIVE"), Some(0));
        assert_eq!(t.value(CURSOR, "FB_ID"), Some(0));
        assert_eq!(t.value(CRTC, "MODE_ID"), Some(99));
        // A second modeset has nothing else to turn off.
        let r = build_modeset(
            &t,
            &objects,
            PIPE,
            &[],
            99,
            &frame,
            ModesetOptions::default(),
        )
        .unwrap();
        assert_eq!(r.get(CRTC2, "ACTIVE"), None);
        assert_eq!(r.get(CURSOR, "FB_ID"), None);
        assert!(r.describe().contains(&format!("{CRTC}.MODE_ID=99")));
    }

    /// Taking a pipe over as another master left it in the same mode: the
    /// plane, the rest turned off as in a modeset, but not the mode, the
    /// CRTC's activity or the connector's routing.
    #[test]
    fn a_kept_mode_touches_neither_mode_nor_routing() {
        let (t, objects) = table();
        let pipe = Pipe {
            connector: CONN2,
            crtc: CRTC,
            plane: PRIMARY,
        };
        let frame = PlaneFrame::full(42, (1920, 1080));
        let options = ModesetOptions {
            keep_mode: true,
            ..ModesetOptions::default()
        };
        let request = build_modeset(&t, &objects, pipe, &[], 88, &frame, options).unwrap();
        assert_eq!(request.get(CRTC, "MODE_ID"), None);
        assert_eq!(request.get(CRTC, "ACTIVE"), None);
        assert_eq!(request.get(CONN2, "CRTC_ID"), None);
        assert_eq!(request.get(PRIMARY, "FB_ID"), Some(42));
        // The previous master's cursor plane on our CRTC goes, as in a
        // modeset; so do the CRTCs nobody drives.
        assert_eq!(request.get(CURSOR, "FB_ID"), Some(0));
        assert_eq!(request.get(CRTC3, "ACTIVE"), Some(0));
        // Without it: the full modeset.
        let full = build_modeset(
            &t,
            &objects,
            pipe,
            &[],
            88,
            &frame,
            ModesetOptions::default(),
        )
        .unwrap();
        assert_eq!(full.get(CRTC, "MODE_ID"), Some(88));
        assert_eq!(full.get(CONN2, "CRTC_ID"), Some(u64::from(CRTC)));
    }
}
