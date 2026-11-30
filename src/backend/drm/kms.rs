//! The KMS device: reading its state, framebuffers, commits.
//!
//! Reading needs no DRM master (the probe reads while another compositor
//! runs). Commits need master; framebuffers do not on current kernels.

use std::{
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
};

use anyhow::Context;
use smithay::reexports::drm::{
    self, ClientCapability, Device as _, DriverCapability,
    buffer::{DrmFourcc, DrmModifier, Handle as GemHandle, PlanarBuffer},
    control::{
        self, AtomicCommitFlags, Device as _, FbCmd2Flags, PlaneType, ResourceHandle,
        atomic::AtomicModeReq, connector, crtc, framebuffer, plane, property,
    },
};

use super::{
    alloc::{Allocator, ScanoutImage},
    assign::CrtcCandidate,
    atomic::{AtomicRequest, KmsObjects, ObjectId, PropTable},
    formats::{MOD_INVALID, PlaneFormats, parse_in_formats},
    hotplug::ConnectorState,
    mode::ModeInfo,
};

/// An open DRM card node.
#[derive(Debug)]
pub struct Card(pub OwnedFd);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl drm::Device for Card {}
impl control::Device for Card {}

impl Card {
    /// Opens a card node directly (no session; for the probe and tests).
    pub fn open(path: &std::path::Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(path)?;
        Ok(Self(file.into()))
    }

    /// Whether this fd is DRM master now. `AUTH_MAGIC` is master-only: it
    /// fails with EACCES for anyone else.
    #[allow(deprecated)] // "open a render node instead": not what this is for
    pub fn is_master(&self) -> bool {
        match self.generate_auth_token() {
            Ok(token) => self.authenticate_auth_token(token).is_ok(),
            Err(_) => false,
        }
    }

    /// Asks for atomic modesetting and universal planes.
    pub fn enable_atomic(&self) -> io::Result<()> {
        self.set_client_capability(ClientCapability::UniversalPlanes, true)?;
        self.set_client_capability(ClientCapability::Atomic, true)
    }

    pub fn driver_name(&self) -> String {
        self.get_driver()
            .map(|d| d.name().to_string_lossy().into_owned())
            .unwrap_or_else(|_| "?".to_string())
    }

    pub fn has_monotonic_timestamps(&self) -> bool {
        self.get_driver_capability(DriverCapability::MonotonicTimestamp)
            .is_ok_and(|v| v != 0)
    }

    /// The cursor plane's buffer size the driver takes
    /// (`DRM_CAP_CURSOR_WIDTH`/`HEIGHT`; 64x64 if it does not say).
    pub fn cursor_size(&self) -> (u32, u32) {
        let cap = |which| {
            self.get_driver_capability(which)
                .ok()
                .filter(|v| *v > 0)
                .unwrap_or(64)
                .min(512) as u32
        };
        (
            cap(DriverCapability::CursorWidth),
            cap(DriverCapability::CursorHeight),
        )
    }

    pub fn supports_addfb2_modifiers(&self) -> bool {
        self.get_driver_capability(DriverCapability::AddFB2Modifiers)
            .is_ok_and(|v| v != 0)
    }
}

/// A plane as limen sees it.
#[derive(Debug, Clone)]
pub struct PlaneInfo {
    pub handle: plane::Handle,
    pub kind: PlaneType,
    pub possible_crtcs: Vec<crtc::Handle>,
    pub formats: PlaneFormats,
    /// The plane has `IN_FORMATS` (explicit modifiers).
    pub has_in_formats: bool,
    pub crtc: Option<crtc::Handle>,
}

/// A connector as limen sees it.
#[derive(Debug, Clone)]
pub struct ConnectorInfo {
    pub handle: connector::Handle,
    pub name: String,
    pub connected: bool,
    pub modes: Vec<control::Mode>,
    pub possible_crtcs: Vec<crtc::Handle>,
    /// The CRTC that drives it now (another compositor's choice).
    pub current_crtc: Option<crtc::Handle>,
    pub size_mm: Option<(u32, u32)>,
    /// Make, model and serial number from the monitor's EDID, if it has one.
    pub identity: Option<super::edid::Identity>,
}

impl ConnectorInfo {
    pub fn state(&self) -> ConnectorState {
        ConnectorState {
            id: self.handle.into(),
            name: self.name.clone(),
            connected: self.connected,
            modes: self.modes.iter().map(ModeInfo::from_drm).collect(),
            identity: self.identity.clone(),
            non_desktop: false,
        }
    }

    /// What the CRTC assignment needs to know of it (`assign.rs`);
    /// `driven` is the CRTC limen drives it with now.
    pub fn crtc_candidate(&self, driven: Option<crtc::Handle>) -> CrtcCandidate {
        CrtcCandidate {
            connector: raw(self.handle),
            possible: self.possible_crtcs.iter().map(|&c| raw(c)).collect(),
            driven: driven.map(raw),
            current: self.current_crtc.map(raw),
        }
    }
}

/// Everything read from the device at one moment.
#[derive(Debug, Clone)]
pub struct KmsState {
    pub objects: KmsObjects,
    pub props: PropTable,
    pub connectors: Vec<ConnectorInfo>,
    pub crtcs: Vec<crtc::Handle>,
    pub planes: Vec<PlaneInfo>,
    /// The mode each CRTC shows now (another master's, the firmware's).
    pub crtc_modes: Vec<(crtc::Handle, Option<control::Mode>)>,
}

fn raw<H: ResourceHandle>(h: H) -> ObjectId {
    let raw: control::RawResourceHandle = h.into();
    raw.get()
}

/// Reads connectors, CRTCs, planes and all their properties. `probe`
/// forces connectors to re-detect (slow; done at start and on hotplug).
/// Why the KMS state is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// At start: nothing is known yet.
    Start,
    /// A udev change of the card, or a resume after a VT switch.
    Rescan,
}

/// Whether connectors are force-probed for `reading`. At start
/// they are; on a udev change the kernel has just probed them (that is what
/// the change says), and on a resume the changes made while away came as
/// udev changes too (connectors without hot-plug detection are polled by
/// the kernel). A forced probe of every connector (EDID reads over DDC)
/// blocks the loop for hundreds of milliseconds.
pub fn probe_on(reading: Reading) -> bool {
    reading == Reading::Start
}

pub fn read_state(card: &Card, probe: bool) -> anyhow::Result<KmsState> {
    let res = card
        .resource_handles()
        .context("DRM_IOCTL_MODE_GETRESOURCES")?;
    let planes = card
        .plane_handles()
        .context("DRM_IOCTL_MODE_GETPLANERESOURCES")?;
    let mut props = PropTable::default();
    let mut names = std::collections::HashMap::new();
    let mut read_props = |props: &mut PropTable, obj: ObjectId, set: control::PropertyValueSet| {
        let (ids, values) = set.as_props_and_values();
        for (&id, &value) in ids.iter().zip(values) {
            let name = names.entry(id).or_insert_with(|| {
                card.get_property(id)
                    .map(|p| p.name().to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            props.insert(obj, name, raw(id), value);
        }
    };

    let mut crtc_modes = Vec::new();
    for &c in res.crtcs() {
        read_props(&mut props, raw(c), card.get_properties(c)?);
        crtc_modes.push((c, card.get_crtc(c).ok().and_then(|info| info.mode())));
    }
    let mut connectors = Vec::new();
    for &handle in res.connectors() {
        let info = card
            .get_connector(handle, probe)
            .with_context(|| format!("reading connector {}", raw(handle)))?;
        read_props(&mut props, raw(handle), card.get_properties(handle)?);
        let identity = props
            .value(raw(handle), "EDID")
            .filter(|b| *b != 0)
            .and_then(|b| card.get_property_blob(b).ok())
            .and_then(|bytes| super::edid::parse(&bytes));
        let mut possible = Vec::new();
        for &enc in info.encoders() {
            if let Ok(e) = card.get_encoder(enc) {
                for c in res.filter_crtcs(e.possible_crtcs()) {
                    if !possible.contains(&c) {
                        possible.push(c);
                    }
                }
            }
        }
        let current_crtc = info
            .current_encoder()
            .and_then(|e| card.get_encoder(e).ok())
            .and_then(|e| e.crtc());
        connectors.push(ConnectorInfo {
            handle,
            name: format!("{}-{}", info.interface().as_str(), info.interface_id()),
            connected: info.state() == connector::State::Connected,
            modes: info.modes().to_vec(),
            possible_crtcs: possible,
            current_crtc,
            size_mm: info.size(),
            identity,
        });
    }

    let mut plane_infos = Vec::new();
    for &handle in &planes {
        let info = card.get_plane(handle)?;
        read_props(&mut props, raw(handle), card.get_properties(handle)?);
        let kind = match props.value(raw(handle), "type") {
            Some(1) => PlaneType::Primary,
            Some(2) => PlaneType::Cursor,
            _ => PlaneType::Overlay,
        };
        let blob = props.value(raw(handle), "IN_FORMATS").filter(|b| *b != 0);
        let (formats, has_in_formats) = match blob.map(|b| card.get_property_blob(b)) {
            Some(Ok(bytes)) => match parse_in_formats(&bytes) {
                Ok(f) => (f, true),
                Err(e) => {
                    tracing::warn!("plane {}: {e}", raw(handle));
                    (
                        PlaneFormats::implicit(info.formats().iter().copied()),
                        false,
                    )
                }
            },
            _ => (
                PlaneFormats::implicit(info.formats().iter().copied()),
                false,
            ),
        };
        plane_infos.push(PlaneInfo {
            handle,
            kind,
            possible_crtcs: res.filter_crtcs(info.possible_crtcs()),
            formats,
            has_in_formats,
            crtc: info.crtc(),
        });
    }

    Ok(KmsState {
        objects: KmsObjects {
            connectors: res.connectors().iter().map(|&h| raw(h)).collect(),
            crtcs: res.crtcs().iter().map(|&h| raw(h)).collect(),
            planes: planes.iter().map(|&h| raw(h)).collect(),
        },
        props,
        connectors,
        crtcs: res.crtcs().to_vec(),
        planes: plane_infos,
        crtc_modes,
    })
}

impl KmsState {
    pub fn connector(&self, id: ObjectId) -> Option<&ConnectorInfo> {
        self.connectors.iter().find(|c| raw(c.handle) == id)
    }

    /// A CRTC by object id.
    pub fn crtc(&self, id: ObjectId) -> Option<crtc::Handle> {
        self.crtcs.iter().copied().find(|&c| raw(c) == id)
    }

    /// The primary plane of a CRTC, not one of `taken` (the primary planes
    /// of limen's other outputs).
    pub fn primary_plane(&self, crtc: crtc::Handle, taken: &[plane::Handle]) -> Option<&PlaneInfo> {
        // A plane already on this CRTC first, then the one that can serve
        // the fewest CRTCs (a plane that can serve several stays for the
        // others).
        let primaries = || {
            self.planes.iter().filter(move |p| {
                p.kind == PlaneType::Primary
                    && p.possible_crtcs.contains(&crtc)
                    && !taken.contains(&p.handle)
            })
        };
        primaries()
            .find(|p| p.crtc == Some(crtc))
            .or_else(|| primaries().min_by_key(|p| p.possible_crtcs.len()))
    }

    /// The connectors as `hotplug` compares them, with their `non-desktop`
    /// property from the table.
    pub fn connector_states(&self) -> Vec<ConnectorState> {
        self.connectors
            .iter()
            .map(|c| ConnectorState {
                non_desktop: self.props.value(raw(c.handle), "non-desktop") == Some(1),
                ..c.state()
            })
            .collect()
    }
}

pub fn object_id<H: ResourceHandle>(h: H) -> ObjectId {
    raw(h)
}

/// A framebuffer of a scan-out image.
#[derive(Debug)]
pub struct Framebuffer {
    pub fb: framebuffer::Handle,
    /// A GEM handle limen imported (Vulkan images); closed with the
    /// framebuffer. GBM buffers own theirs.
    pub imported: Option<GemHandle>,
}

struct Planar<'a> {
    image: &'a ScanoutImage,
    handle: GemHandle,
}

impl PlanarBuffer for Planar<'_> {
    fn size(&self) -> (u32, u32) {
        self.image.dmabuf.size
    }
    fn format(&self) -> DrmFourcc {
        self.image.dmabuf.fourcc
    }
    fn modifier(&self) -> Option<DrmModifier> {
        match self.image.dmabuf.modifier {
            MOD_INVALID => None,
            m => Some(DrmModifier::from(m)),
        }
    }
    fn pitches(&self) -> [u32; 4] {
        let mut out = [0; 4];
        for (o, p) in out.iter_mut().zip(&self.image.dmabuf.planes) {
            *o = p.stride;
        }
        out
    }
    fn handles(&self) -> [Option<GemHandle>; 4] {
        let mut out = [None; 4];
        for o in out.iter_mut().take(self.image.dmabuf.planes.len()) {
            *o = Some(self.handle);
        }
        out
    }
    fn offsets(&self) -> [u32; 4] {
        let mut out = [0; 4];
        for (o, p) in out.iter_mut().zip(&self.image.dmabuf.planes) {
            *o = p.offset;
        }
        out
    }
}

/// The GEM handle of an image on this card: GBM buffers made on the card
/// have one; Vulkan dmabufs are imported (`DRM_IOCTL_PRIME_FD_TO_HANDLE`,
/// which also works on a render node).
pub fn gem_handle(
    card: &impl control::Device,
    image: &ScanoutImage,
) -> io::Result<(GemHandle, bool)> {
    if image.allocator == Allocator::Gbm
        && let Some(bo) = &image.gbm
    {
        // SAFETY: the u32 member of the handle union is the GEM handle.
        let handle = unsafe { bo.handle().u32_ };
        if let Some(h) = control::from_u32(handle) {
            return Ok((h, false));
        }
    }
    let handle = card.prime_fd_to_buffer(image.dmabuf.fd.as_fd())?;
    Ok((handle, true))
}

/// Registers a scan-out image as a KMS framebuffer (`ADDFB2`, with
/// modifiers when the image has an explicit one).
pub fn add_framebuffer(card: &Card, image: &ScanoutImage) -> io::Result<Framebuffer> {
    let (handle, imported) = gem_handle(card, image)?;
    let planar = Planar { image, handle };
    let flags = if planar.modifier().is_some() {
        FbCmd2Flags::MODIFIERS
    } else {
        FbCmd2Flags::empty()
    };
    match card.add_planar_framebuffer(&planar, flags) {
        Ok(fb) => Ok(Framebuffer {
            fb,
            imported: imported.then_some(handle),
        }),
        Err(e) => {
            if imported {
                let _ = card.close_buffer(handle);
            }
            Err(e)
        }
    }
}

/// A client's dmabuf as a framebuffer, shown as `fourcc` (its own format
/// or its variant without alpha, the same layout): for direct scan-out.
pub fn add_client_framebuffer(
    card: &Card,
    dmabuf: &smithay::backend::allocator::dmabuf::Dmabuf,
    fourcc: DrmFourcc,
) -> io::Result<Framebuffer> {
    use smithay::backend::allocator::Buffer as _;
    let fd = dmabuf
        .handles()
        .next()
        .ok_or_else(|| io::Error::other("a dmabuf without planes"))?;
    let handle = card.prime_fd_to_buffer(fd)?;
    struct Client<'a> {
        dmabuf: &'a smithay::backend::allocator::dmabuf::Dmabuf,
        fourcc: DrmFourcc,
        handle: GemHandle,
    }
    impl PlanarBuffer for Client<'_> {
        fn size(&self) -> (u32, u32) {
            let s = self.dmabuf.size();
            (s.w as u32, s.h as u32)
        }
        fn format(&self) -> DrmFourcc {
            self.fourcc
        }
        fn modifier(&self) -> Option<DrmModifier> {
            match u64::from(self.dmabuf.format().modifier) {
                MOD_INVALID => None,
                m => Some(DrmModifier::from(m)),
            }
        }
        fn pitches(&self) -> [u32; 4] {
            let mut out = [0; 4];
            for (o, p) in out.iter_mut().zip(self.dmabuf.strides()) {
                *o = p;
            }
            out
        }
        fn handles(&self) -> [Option<GemHandle>; 4] {
            let mut out = [None; 4];
            for o in out.iter_mut().take(self.dmabuf.num_planes()) {
                *o = Some(self.handle);
            }
            out
        }
        fn offsets(&self) -> [u32; 4] {
            let mut out = [0; 4];
            for (o, p) in out.iter_mut().zip(self.dmabuf.offsets()) {
                *o = p;
            }
            out
        }
    }
    let planar = Client {
        dmabuf,
        fourcc,
        handle,
    };
    let flags = if planar.modifier().is_some() {
        FbCmd2Flags::MODIFIERS
    } else {
        FbCmd2Flags::empty()
    };
    let result = card.add_planar_framebuffer(&planar, flags);
    // The framebuffer holds its own reference to the object: the handle is
    // closed at once (PRIME_FD_TO_HANDLE gives the same number
    // for the same buffer imported again, so a handle kept per framebuffer
    // was closed by the first removal while a newer framebuffer still
    // named it, and later a stranger's).
    let _ = card.close_buffer(handle);
    result.map(|fb| Framebuffer { fb, imported: None })
}

pub fn remove_framebuffer(card: &Card, fb: Framebuffer) {
    if let Err(e) = card.destroy_framebuffer(fb.fb) {
        tracing::warn!("DRM_IOCTL_MODE_RMFB: {e}");
    }
    if let Some(h) = fb.imported {
        let _ = card.close_buffer(h);
    }
}

/// `DRM_IOCTL_MODE_CLOSEFB` (Linux 6.9): the framebuffer's handle goes, but
/// a plane showing it keeps it until the next commit replaces it.
const DRM_IOCTL_MODE_CLOSEFB: libc::c_ulong = 0xC008_64D0;

/// Closes a framebuffer, leaving it on the plane that shows it
/// (`handover`). `Err` where the kernel has no `CLOSEFB`; the caller
/// removes it then.
pub fn close_framebuffer(card: &Card, fb: &Framebuffer) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct DrmModeClosefb {
        fb_id: u32,
        pad: u32,
    }
    let mut arg = DrmModeClosefb {
        fb_id: object_id(fb.fb),
        pad: 0,
    };
    // SAFETY: the ioctl takes a pointer to this struct, which outlives it.
    let r = unsafe {
        libc::ioctl(
            card.as_fd().as_raw_fd(),
            DRM_IOCTL_MODE_CLOSEFB as _,
            &mut arg as *mut DrmModeClosefb,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    if let Some(h) = fb.imported {
        let _ = card.close_buffer(h);
    }
    Ok(())
}

/// Makes an atomic commit.
pub fn commit(card: &Card, request: &AtomicRequest, flags: AtomicCommitFlags) -> io::Result<()> {
    let mut req = AtomicModeReq::new();
    for (&(object, prop), &value) in &request.entries {
        let (Some(object), Some(prop)) = (
            control::RawResourceHandle::new(object),
            control::from_u32::<property::Handle>(prop),
        ) else {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        };
        req.add_raw_property(object, prop, value);
    }
    card.atomic_commit(flags, req)
}

/// A mode as a property blob for `MODE_ID`.
pub fn mode_blob(card: &Card, mode: &control::Mode) -> io::Result<u64> {
    match card.create_property_blob(mode)? {
        property::Value::Blob(id) => Ok(id),
        _ => Err(io::Error::other("unexpected property value for a blob")),
    }
}

pub fn destroy_blob(card: &Card, blob: u64) {
    if blob != 0 {
        let _ = card.destroy_property_blob(blob);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `DRM_IOWR(0xD0, struct drm_mode_closefb)`: read and write, 8 bytes,
    /// type 'd'.
    #[test]
    fn closefb_is_the_kernels_ioctl() {
        let iowr: libc::c_ulong = (3 << 30) | (8 << 16) | ((b'd' as libc::c_ulong) << 8) | 0xD0;
        assert_eq!(DRM_IOCTL_MODE_CLOSEFB, iowr);
    }

    fn h<T: From<control::RawResourceHandle>>(id: u32) -> T {
        control::from_u32(id).unwrap()
    }

    fn plane(id: u32, kind: PlaneType, crtcs: &[u32], on: Option<u32>) -> PlaneInfo {
        PlaneInfo {
            handle: h(id),
            kind,
            possible_crtcs: crtcs.iter().map(|&c| h(c)).collect(),
            formats: PlaneFormats::default(),
            has_in_formats: true,
            crtc: on.map(h),
        }
    }

    fn state(connector: ConnectorInfo) -> KmsState {
        KmsState {
            objects: KmsObjects::default(),
            props: PropTable::default(),
            connectors: vec![connector],
            crtcs: vec![h(40), h(41)],
            planes: vec![
                plane(30, PlaneType::Primary, &[40], None),
                plane(31, PlaneType::Cursor, &[40, 41], Some(41)),
                plane(32, PlaneType::Primary, &[41], Some(41)),
                plane(33, PlaneType::Primary, &[40, 41], Some(40)),
            ],
            crtc_modes: Vec::new(),
        }
    }

    fn connector(current: Option<u32>) -> ConnectorInfo {
        ConnectorInfo {
            handle: h(90),
            name: "HDMI-A-1".into(),
            connected: true,
            modes: vec![],
            possible_crtcs: vec![h(40), h(41)],
            current_crtc: current.map(h),
            size_mm: None,
            identity: None,
        }
    }

    #[test]
    fn describes_the_connector_for_the_assignment() {
        let s = state(connector(Some(41)));
        assert_eq!(
            s.connectors[0].crtc_candidate(Some(h(40))),
            CrtcCandidate {
                connector: 90,
                possible: vec![40, 41],
                driven: Some(40),
                current: Some(41),
            }
        );
        assert_eq!(s.crtc(41), Some(h(41)));
        assert_eq!(s.crtc(42), None);
    }

    /// The `non-desktop` property of a connector's table is what
    /// `hotplug::ConnectorState::usable` refuses (`hotplug::tests::
    /// a_vr_headset_is_not_an_output`); absent or 0, a monitor.
    #[test]
    fn a_non_desktop_connector_is_read_from_its_properties() {
        let mut s = state(connector(None));
        assert!(!s.connector_states()[0].non_desktop);
        s.props.insert(90, "non-desktop", 7, 0);
        assert!(!s.connector_states()[0].non_desktop);
        s.props.insert(90, "non-desktop", 7, 1);
        assert!(s.connector_states()[0].non_desktop);
    }

    #[test]
    fn picks_the_primary_plane_already_on_the_crtc() {
        let s = state(connector(None));
        let id = |p: Option<&PlaneInfo>| p.map(|p| object_id(p.handle));
        // Plane 33 can drive both CRTCs and is on 40 now: keep it there.
        assert_eq!(id(s.primary_plane(h(40), &[])), Some(33));
        assert_eq!(id(s.primary_plane(h(41), &[])), Some(32));
        // Never the cursor plane.
        assert!(s.primary_plane(h(42), &[]).is_none());
        // Plane 33 drives another output: 30, the one only for CRTC 40.
        assert_eq!(id(s.primary_plane(h(40), &[h(33)])), Some(30));
        // Plane 32 drives another output: 33 may serve CRTC 41.
        assert_eq!(id(s.primary_plane(h(41), &[h(32)])), Some(33));
        assert!(s.primary_plane(h(41), &[h(32), h(33)]).is_none());
    }
}
