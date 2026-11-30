//! `limen --drm-probe`: what the DRM backend would do on this machine,
//! without doing it.
//!
//! The probe never becomes DRM master on purpose and never commits. It
//! opens the card node directly (no seat), reads connectors, CRTCs and
//! planes with their properties and `IN_FORMATS`, opens the Vulkan device
//! that drives the card, intersects the plane's modifiers with what Vulkan
//! can render and export, allocates one scan-out image per allocator,
//! registers it as a framebuffer (`ADDFB2`, allowed without master) and
//! removes it again, and exports one sync file. It is safe to run inside a
//! running session: the compositor there stays master and nothing on
//! screen changes.
//!
//! If the card was opened while nobody was master, the kernel makes the
//! opener master; the probe then drops master at once and says so.

use std::{
    fmt::Write as _,
    os::fd::AsFd,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context;
use smithay::reexports::drm::control::{Device as _, PlaneType};

use super::{
    alloc::{self, Allocator, ScanoutImage},
    assign::assign_crtcs,
    atomic::{ModesetOptions, PlaneFrame, build_modeset},
    formats::{
        FormatPreference, PlaneFormats, choose_format, fourcc_name, modifier_name, scanout_format,
    },
    gpu::{AdapterChoice, VulkanCtx, create_gpu},
    kms::{self, Card, KmsState},
    mode::{ModeInfo, ModeRequest, choose_mode},
    sync::{SyncFdExporter, can_export_sync_fd, sync_file_status, wait_sync_file},
};

#[derive(Debug, Clone, Default)]
pub struct ProbeOptions {
    /// The card node; default: the seat's primary GPU, else the first card.
    pub device: Option<PathBuf>,
    pub mode: Option<ModeRequest>,
    pub connector: Option<String>,
    pub format: FormatPreference,
}

/// The card node to use when none is given.
pub fn default_card() -> Option<PathBuf> {
    if let Ok(Some(path)) = smithay::backend::udev::primary_gpu("seat0") {
        return Some(path);
    }
    if let Ok(mut all) = smithay::backend::udev::all_gpus("seat0")
        && !all.is_empty()
    {
        return Some(all.remove(0));
    }
    let mut cards: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("card"))
        })
        .collect();
    cards.sort();
    cards.into_iter().next()
}

/// The render node of the same device as a card node.
pub fn render_node_for(card: &Path) -> Option<PathBuf> {
    let name = card.file_name()?.to_str()?;
    let dir = std::fs::read_dir(format!("/sys/class/drm/{name}/device/drm")).ok()?;
    dir.filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .find(|n| n.starts_with("renderD"))
        .map(|n| PathBuf::from("/dev/dri").join(n))
}

fn rdev(path: &Path) -> Option<libc::dev_t> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .map(|m| m.rdev() as libc::dev_t)
}

/// Runs the probe and prints the report on stdout.
pub fn run(options: ProbeOptions) -> anyhow::Result<()> {
    let mut out = String::new();
    let result = probe(&options, &mut out);
    print!("{out}");
    result
}

fn probe(options: &ProbeOptions, out: &mut String) -> anyhow::Result<()> {
    let card_path = options
        .device
        .clone()
        .or_else(default_card)
        .context("no DRM card found")?;
    let render_path = render_node_for(&card_path);
    writeln!(out, "limen DRM probe")?;
    writeln!(out, "  card:        {}", card_path.display())?;
    writeln!(
        out,
        "  render node: {}",
        render_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none".into())
    )?;

    let card = match Card::open(&card_path) {
        Ok(card) => Some(card),
        Err(e) => {
            writeln!(
                out,
                "  cannot open the card: {e} (errno {}). KMS state, framebuffers and modesets \
                 cannot be probed as this user; only the Vulkan side follows.",
                e.raw_os_error().unwrap_or(0)
            )?;
            None
        }
    };
    if let Some(card) = &card {
        if card.is_master() {
            // Nobody was master: the kernel made us master on open. Drop it
            // so that the compositor that wants it can take it.
            let dropped = smithay::reexports::drm::Device::release_master_lock(card);
            writeln!(
                out,
                "  WARNING: the card had no DRM master, so opening it made the probe master; \
                 dropped it again ({}).",
                match dropped {
                    Ok(()) => "ok".to_string(),
                    Err(e) => format!("failed: {e}"),
                }
            )?;
        } else {
            writeln!(out, "  DRM master:  not master (good: read-only probe)")?;
        }
    }

    let state = match &card {
        Some(card) => Some(probe_kms(card, options, out)?),
        None => None,
    };
    if let (Some(card), Some(state)) = (&card, &state) {
        probe_cursor(card, state, options, out)?;
    }

    // The GPU that drives the card.
    let dev = rdev(&card_path)
        .or_else(|| render_path.as_deref().and_then(rdev))
        .context("cannot stat the card node")?;
    let gpu = create_gpu(AdapterChoice::DrmNode(dev))?;
    let ctx = VulkanCtx::new(&gpu)?;
    writeln!(out, "\nVulkan")?;
    writeln!(
        out,
        "  adapter:     {} ({})",
        gpu.info.name, gpu.info.driver_info
    )?;
    writeln!(out, "  DRM nodes:   {:?}", ctx.drm_nodes)?;
    writeln!(
        out,
        "  dmabuf import (VULKAN_EXTERNAL_MEMORY_DMA_BUF): {}",
        ctx.dmabuf_import
    )?;
    writeln!(
        out,
        "  sync file export (SYNC_FD semaphores): {}",
        can_export_sync_fd(&ctx)
    )?;

    // The pipes and modes the backend would choose; buffers are tried at
    // the first one's size.
    let chosen = state.as_ref().map(|s| choose_pipes(s, options));
    let pipes = chosen.as_ref().map(|c| c.pipes.clone()).unwrap_or_default();
    let pipe = pipes.first();
    let size = match pipe {
        Some(p) => (u32::from(p.mode.size().0), u32::from(p.mode.size().1)),
        None => options
            .mode
            .map(|m| (u32::from(m.size.0), u32::from(m.size.1)))
            .unwrap_or((1920, 1080)),
    };

    writeln!(out, "\nVulkan modifiers at {}x{}", size.0, size.1)?;
    for fourcc in FormatPreference::Auto.candidates() {
        let Some(format) = scanout_format(fourcc) else {
            continue;
        };
        writeln!(
            out,
            "  {fourcc} (as {:?}{}):",
            format.vk,
            if format.swap_rb {
                ", red/blue swapped"
            } else {
                ""
            }
        )?;
        let support = ctx.modifier_support(format.vk, size);
        if support.is_empty() {
            writeln!(out, "    none")?;
        }
        for m in support {
            writeln!(
                out,
                "    {}  planes {}  render+export {}  import {}",
                modifier_name(m.modifier),
                m.memory_planes,
                m.exportable,
                m.importable
            )?;
        }
    }

    // The format choice against the plane (or, without the card, against
    // Vulkan alone).
    let plane_formats = match (&state, pipe) {
        (Some(state), Some(p)) => state
            .planes
            .iter()
            .find(|pl| pl.handle == p.plane)
            .map(|pl| pl.formats.clone()),
        _ => None,
    };
    let vulkan_only = plane_formats.is_none();
    let plane_formats = plane_formats.unwrap_or_else(|| PlaneFormats {
        formats: FormatPreference::Auto
            .candidates()
            .into_iter()
            .filter_map(scanout_format)
            .map(|f| (f.fourcc as u32, ctx.exportable_modifiers(&f, size)))
            .collect(),
    });
    let choice = choose_format(&plane_formats, options.format, |f| {
        ctx.exportable_modifiers(f, size)
    });
    writeln!(
        out,
        "\nFormat choice{}",
        if vulkan_only {
            " (Vulkan only: the plane's IN_FORMATS could not be read)"
        } else {
            ""
        }
    )?;
    match &choice {
        Some(c) => {
            writeln!(out, "  format:      {}", c.format.fourcc)?;
            writeln!(
                out,
                "  common modifiers: {}",
                if c.modifiers.is_empty() {
                    "none (GBM fallback only)".to_string()
                } else {
                    c.modifiers
                        .iter()
                        .map(|m| modifier_name(*m))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            )?;
        }
        None => writeln!(out, "  no scan-out format limen can render")?,
    }

    // Sync file: export one for an empty submission.
    writeln!(out, "\nSync file")?;
    match probe_sync_file(&gpu, &ctx) {
        Ok(line) => writeln!(out, "  {line}")?,
        Err(e) => writeln!(out, "  failed: {e:#}")?,
    }

    // Allocation, PRIME import and framebuffers.
    let Some(choice) = choice else {
        return Ok(());
    };
    writeln!(out, "\nScan-out buffers")?;
    let render_card = render_path.as_deref().and_then(|p| Card::open(p).ok());
    let mut images: Vec<(Allocator, anyhow::Result<ScanoutImage>)> = Vec::new();
    if !choice.modifiers.is_empty() {
        images.push((
            Allocator::Vulkan,
            alloc::allocate_vulkan(&ctx, size, &choice.format, &choice.modifiers),
        ));
    }
    let gbm_fd = card
        .as_ref()
        .map(|c| c.0.try_clone())
        .or_else(|| render_card.as_ref().map(|c| c.0.try_clone()));
    match gbm_fd {
        Some(Ok(fd)) => match smithay::reexports::gbm::Device::new(Card(fd)) {
            Ok(gbm) => {
                writeln!(out, "  GBM backend: {}", gbm.backend_name())?;
                let mods = if choice.plane_modifiers.is_empty() {
                    choice.modifiers.clone()
                } else {
                    choice.plane_modifiers.clone()
                };
                let image = alloc::allocate_gbm(&gbm, &gpu.device, size, &choice.format, &mods);
                images.push((Allocator::Gbm, image));
            }
            Err(e) => writeln!(out, "  GBM: cannot create a device: {e}")?,
        },
        _ => writeln!(out, "  GBM: no node to open")?,
    }
    for (allocator, image) in &images {
        match image {
            Ok(image) => {
                writeln!(
                    out,
                    "  {allocator:?}: allocated {} {}x{}, modifier {}, planes {:?}",
                    image.dmabuf.fourcc,
                    size.0,
                    size.1,
                    modifier_name(image.dmabuf.modifier),
                    image.dmabuf.planes
                )?;
                if let Some(rc) = &render_card {
                    match rc.prime_fd_to_buffer(image.dmabuf.fd.as_fd()) {
                        Ok(h) => {
                            writeln!(
                                out,
                                "    PRIME import on the render node: ok (GEM handle {h:?})"
                            )?;
                            let _ = rc.close_buffer(h);
                        }
                        Err(e) => writeln!(out, "    PRIME import on the render node: {e}")?,
                    }
                }
                if let Some(card) = &card {
                    match kms::add_framebuffer(card, image) {
                        Ok(fb) => {
                            writeln!(
                                out,
                                "    ADDFB2 on the card: ok (framebuffer {:?}); removed again",
                                fb.fb
                            )?;
                            // Would the plane take it? Only a TEST_ONLY
                            // commit could say, and that needs master.
                            if let Some(state) = &state {
                                let frame = PlaneFrame::full(kms::object_id(fb.fb), size);
                                for p in &pipes {
                                    let others: Vec<_> = pipes
                                        .iter()
                                        .filter(|o| o.connector != p.connector)
                                        .map(ChosenPipe::ids)
                                        .collect();
                                    match build_modeset(
                                        &state.props,
                                        &state.objects,
                                        p.ids(),
                                        &others,
                                        1,
                                        &frame,
                                        ModesetOptions::default(),
                                    ) {
                                        Ok(r) => writeln!(
                                            out,
                                            "    the first modeset of {} would set {} properties \
                                             (sparing {} other pipe(s))",
                                            p.name,
                                            r.len(),
                                            others.len()
                                        )?,
                                        Err(e) => writeln!(
                                            out,
                                            "    the modeset of {} cannot be built: {e}",
                                            p.name
                                        )?,
                                    }
                                }
                            }
                            kms::remove_framebuffer(card, fb);
                        }
                        Err(e) => writeln!(
                            out,
                            "    ADDFB2 on the card: FAILED: {e} (errno {})",
                            e.raw_os_error().unwrap_or(0)
                        )?,
                    }
                }
            }
            Err(e) => writeln!(out, "  {allocator:?}: allocation failed: {e:#}")?,
        }
    }
    drop(images);
    if let Err(e) = gpu.wait_idle(crate::render::device::GPU_WAIT) {
        writeln!(
            out,
            "  waiting for the GPU before freeing the images: {e:#}"
        )?;
    }
    Ok(())
}

/// The connector, CRTC, primary plane and mode the backend would use for
/// one output.
#[derive(Debug, Clone)]
pub struct ChosenPipe {
    pub name: String,
    pub connector: smithay::reexports::drm::control::connector::Handle,
    pub crtc: smithay::reexports::drm::control::crtc::Handle,
    pub plane: smithay::reexports::drm::control::plane::Handle,
    pub mode: smithay::reexports::drm::control::Mode,
}

impl ChosenPipe {
    pub fn ids(&self) -> super::atomic::Pipe {
        super::atomic::Pipe {
            connector: kms::object_id(self.connector),
            crtc: kms::object_id(self.crtc),
            plane: kms::object_id(self.plane),
        }
    }
}

/// What the backend would drive at start: a pipe per connected connector
/// that gets a CRTC (`assign.rs`, nothing driven yet), and the connectors
/// left out, with why.
#[derive(Debug, Clone, Default)]
pub struct Chosen {
    pub pipes: Vec<ChosenPipe>,
    pub left_out: Vec<(String, &'static str)>,
}

pub fn choose_pipes(state: &KmsState, options: &ProbeOptions) -> Chosen {
    let states = state.connector_states();
    let wanted: Vec<&kms::ConnectorInfo> =
        super::hotplug::wanted(&states, options.connector.as_deref())
            .filter_map(|c| state.connector(c.id))
            .collect();
    let candidates: Vec<_> = wanted.iter().map(|c| c.crtc_candidate(None)).collect();
    let assignment = assign_crtcs(&candidates);
    let mut chosen = Chosen::default();
    let mut planes = Vec::new();
    for connector in wanted {
        let Some(crtc) = assignment
            .crtc(kms::object_id(connector.handle))
            .and_then(|c| state.crtc(c))
        else {
            chosen
                .left_out
                .push((connector.name.clone(), "no free CRTC"));
            continue;
        };
        let Some(plane) = state.primary_plane(crtc, &planes) else {
            chosen
                .left_out
                .push((connector.name.clone(), "no free primary plane"));
            continue;
        };
        planes.push(plane.handle);
        let modes: Vec<ModeInfo> = connector.modes.iter().map(ModeInfo::from_drm).collect();
        let Some(mode) = choose_mode(&modes, options.mode).map(|i| connector.modes[i]) else {
            chosen.left_out.push((connector.name.clone(), "no mode"));
            continue;
        };
        chosen.pipes.push(ChosenPipe {
            name: connector.name.clone(),
            connector: connector.handle,
            crtc,
            plane: plane.handle,
            mode,
        });
    }
    chosen
}

fn probe_kms(card: &Card, options: &ProbeOptions, out: &mut String) -> anyhow::Result<KmsState> {
    writeln!(out, "  driver:      {}", card.driver_name())?;
    writeln!(
        out,
        "  monotonic timestamps: {}",
        card.has_monotonic_timestamps()
    )?;
    writeln!(
        out,
        "  ADDFB2 modifiers:     {}",
        card.supports_addfb2_modifiers()
    )?;
    match card.enable_atomic() {
        Ok(()) => writeln!(out, "  atomic modesetting:   yes")?,
        Err(e) => writeln!(out, "  atomic modesetting:   NO ({e}); limen needs it")?,
    }
    let state = kms::read_state(card, false)?;
    let chosen = choose_pipes(&state, options);

    writeln!(out, "\nConnectors")?;
    for c in &state.connectors {
        let id = kms::object_id(c.handle);
        writeln!(
            out,
            "  {} (id {id}): {}{}",
            c.name,
            if c.connected {
                "connected"
            } else {
                "disconnected"
            },
            c.size_mm
                .map(|(w, h)| format!(", {w}x{h} mm"))
                .unwrap_or_default()
        )?;
        if !c.connected {
            continue;
        }
        let modes: Vec<ModeInfo> = c.modes.iter().map(ModeInfo::from_drm).collect();
        let pick = choose_mode(&modes, options.mode);
        for (i, m) in modes.iter().enumerate() {
            writeln!(
                out,
                "    {}x{}@{:.3}{}{}{}",
                m.size.0,
                m.size.1,
                f64::from(m.refresh_mhz) / 1000.0,
                if m.preferred { " preferred" } else { "" },
                if m.interlaced { " interlaced" } else { "" },
                if pick == Some(i) { "  <- chosen" } else { "" }
            )?;
        }
        writeln!(
            out,
            "    current CRTC: {:?}; possible CRTCs: {:?}",
            c.current_crtc.map(kms::object_id),
            c.possible_crtcs
                .iter()
                .map(|h| kms::object_id(*h))
                .collect::<Vec<_>>()
        )?;
        let pipe = chosen.pipes.iter().find(|p| p.connector == c.handle);
        let left_out = chosen.left_out.iter().find(|(n, _)| n == &c.name);
        match (pipe, left_out) {
            (Some(p), _) => writeln!(
                out,
                "    would be driven by CRTC {} with primary plane {}",
                kms::object_id(p.crtc),
                kms::object_id(p.plane)
            )?,
            (None, Some((_, why))) => writeln!(out, "    would NOT be driven: {why}")?,
            (None, None) => writeln!(
                out,
                "    would not be driven (--drm-connector names another, or no modes)"
            )?,
        }
        for name in [
            "vrr_capable",
            "max bpc",
            "Colorspace",
            "HDR_OUTPUT_METADATA",
            "DPMS",
            "link-status",
            "non-desktop",
        ] {
            if let Some(v) = state.props.value(id, name) {
                writeln!(out, "    {name} = {v}")?;
            }
        }
    }

    writeln!(out, "\nCRTCs")?;
    for &crtc in &state.crtcs {
        let id = kms::object_id(crtc);
        let info = card.get_crtc(crtc)?;
        writeln!(
            out,
            "  {id}: {}{}",
            if state.props.value(id, "ACTIVE") == Some(1) {
                "active"
            } else {
                "inactive"
            },
            info.mode()
                .map(|m| format!(", {}x{}@{}", m.size().0, m.size().1, m.vrefresh()))
                .unwrap_or_default()
        )?;
        let names: Vec<&str> = state.props.names(id);
        writeln!(out, "    properties: {}", names.join(", "))?;
        // Night light (`gamma.rs`): how this CRTC takes a ramp.
        let gamma = match super::gamma::mode(&state.props, id, info.gamma_length()) {
            Some(super::gamma::GammaMode::Lut { size }) => format!(
                "GAMMA_LUT of {size} entries (now blob {})",
                state.props.value(id, "GAMMA_LUT").unwrap_or(0)
            ),
            Some(super::gamma::GammaMode::Legacy { size }) => {
                format!("legacy gamma of {size} entries (no GAMMA_LUT)")
            }
            None => "none".to_string(),
        };
        writeln!(
            out,
            "    gamma: {gamma}; legacy gamma size {}",
            info.gamma_length()
        )?;
    }

    writeln!(out, "\nPlanes")?;
    for p in &state.planes {
        let id = kms::object_id(p.handle);
        let kind = match p.kind {
            PlaneType::Primary => "primary",
            PlaneType::Cursor => "cursor",
            PlaneType::Overlay => "overlay",
        };
        writeln!(
            out,
            "  {id}: {kind}, CRTCs {:?}, on CRTC {:?}, IN_FORMATS {}, IN_FENCE_FD {}",
            p.possible_crtcs
                .iter()
                .map(|h| kms::object_id(*h))
                .collect::<Vec<_>>(),
            p.crtc.map(kms::object_id),
            p.has_in_formats,
            state.props.has(id, "IN_FENCE_FD"),
        )?;
        if p.kind != PlaneType::Primary {
            continue;
        }
        let listed: Vec<String> = p.formats.formats.keys().map(|f| fourcc_name(*f)).collect();
        writeln!(out, "    formats: {}", listed.join(" "))?;
        for fourcc in FormatPreference::Auto.candidates() {
            let mods = p.formats.modifiers(fourcc);
            if mods.is_empty() {
                continue;
            }
            writeln!(out, "    {fourcc}:")?;
            for m in mods {
                writeln!(out, "      {}", modifier_name(*m))?;
            }
        }
    }

    writeln!(out, "\nWhat --backend drm would drive")?;
    for c in &chosen.pipes {
        writeln!(
            out,
            "  output {} (connector {}) -> CRTC {} -> primary plane {}, mode {}x{}@{:.3}",
            c.name,
            kms::object_id(c.connector),
            kms::object_id(c.crtc),
            kms::object_id(c.plane),
            c.mode.size().0,
            c.mode.size().1,
            f64::from(super::mode::refresh_mhz(&c.mode)) / 1000.0
        )?;
    }
    for (name, why) in &chosen.left_out {
        writeln!(
            out,
            "  {name}: not driven ({why}); driven once a CRTC is free"
        )?;
    }
    if chosen.pipes.is_empty() {
        writeln!(
            out,
            "  nothing: no connected connector with a CRTC and a primary plane"
        )?;
    }
    Ok(state)
}

/// The cursor plane each output would use (`cursor.rs`): the plane, what
/// it takes, its buffer size, and whether its buffers can be made (a dumb
/// buffer, else GBM `CURSOR | WRITE`, registered with `ADDFB2`; neither
/// needs master). Nothing is shown.
fn probe_cursor(
    card: &Card,
    state: &KmsState,
    options: &ProbeOptions,
    out: &mut String,
) -> anyhow::Result<()> {
    use super::{cursor, planes};
    writeln!(out, "\nCursor plane")?;
    let cap = card.cursor_size();
    writeln!(
        out,
        "  DRM_CAP_CURSOR_WIDTH/HEIGHT: {}x{} (64x64 if the driver does not say)",
        cap.0, cap.1
    )?;
    let candidates: Vec<_> = state
        .planes
        .iter()
        .map(|p| {
            (
                kms::object_id(p.handle),
                p.kind == PlaneType::Cursor,
                p.possible_crtcs
                    .iter()
                    .map(|c| kms::object_id(*c))
                    .collect(),
                p.formats.clone(),
            )
        })
        .collect();
    let gbm = card
        .0
        .try_clone()
        .ok()
        .and_then(|fd| smithay::reexports::gbm::Device::new(Card(fd)).ok());
    let mut taken = Vec::new();
    for pipe in &choose_pipes(state, options).pipes {
        let Some(plane) = planes::cursor_plane(&candidates, kms::object_id(pipe.crtc), &taken)
        else {
            writeln!(
                out,
                "  output {}: no cursor plane that takes ARGB8888 linear (the cursor is composed)",
                pipe.name
            )?;
            continue;
        };
        taken.push(plane);
        let modifiers: Vec<String> = state
            .planes
            .iter()
            .find(|p| kms::object_id(p.handle) == plane)
            .map(|p| {
                p.formats
                    .modifiers(drm_fourcc::DrmFourcc::Argb8888)
                    .iter()
                    .map(|m| modifier_name(*m))
                    .collect()
            })
            .unwrap_or_default();
        let hints = state
            .props
            .value(plane, "SIZE_HINTS")
            .filter(|b| *b != 0)
            .and_then(|b| card.get_property_blob(b).ok())
            .map(|b| cursor::parse_size_hints(&b))
            .unwrap_or_default();
        let size = cursor::buffer_size(&hints, cap);
        writeln!(
            out,
            "  output {}: cursor plane {plane}, ARGB8888 modifiers [{}], SIZE_HINTS {:?}, \
             buffers {}x{}",
            pipe.name,
            modifiers.join(", "),
            hints,
            size.0,
            size.1
        )?;
        match cursor::Buffer::allocate(card, gbm.as_ref(), size, cursor::buffer_preference()) {
            Ok(buffer) => {
                writeln!(
                    out,
                    "    a {:?} cursor buffer with a framebuffer: ok",
                    buffer.kind()
                )?;
                buffer.free(card);
            }
            Err(e) => writeln!(
                out,
                "    no cursor buffer: {e:#} (the cursor would be composed)"
            )?,
        }
    }
    Ok(())
}

/// Exports a sync file for an empty submission and checks it signals.
pub fn probe_sync_file(gpu: &crate::render::GpuDevice, ctx: &VulkanCtx) -> anyhow::Result<String> {
    let mut exporter = SyncFdExporter::new(ctx)?;
    let encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("probe"),
        });
    let (_, fd) = exporter.submit(gpu, [encoder.finish()]);
    let fd = fd?.context("the submission did not take the semaphore, or it signalled already")?;
    let status = sync_file_status(fd.as_fd()).context("SYNC_IOC_FILE_INFO")?;
    let signalled = wait_sync_file(fd.as_fd(), Duration::from_secs(5))?;
    Ok(format!(
        "exported: timeline {:?}, {} fence(s), status {} at export; signalled within 5 s: {signalled}",
        status.name, status.fences, status.status
    ))
}
