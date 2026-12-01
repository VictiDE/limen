//! The `limen_materials_v1` and `ext-background-effect-v1` servers, driven by
//! a Wayland client inside the test: requests are flushed, the compositor's
//! loop runs, and a `wl_display.sync` tells when the compositor has handled
//! everything. Region state is read back from the compositor.

use std::{
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use limen::protocol::materials::{
    MaterialRegion, RoundedRect, current_background_blur, current_regions,
};
use limen_protocols::materials::client::{
    limen_material_group_v1::LimenMaterialGroupV1,
    limen_material_manager_v1::{self, LimenMaterialManagerV1},
    limen_material_region_v1::{self, LimenMaterialRegionV1},
    limen_surface_materials_v1::LimenSurfaceMaterialsV1,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface as ServerSurface;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::WaylandError,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_region::WlRegion,
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    ext::background_effect::v1::client::{
        ext_background_effect_manager_v1::{self, ExtBackgroundEffectManagerV1},
        ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
    },
    xdg::shell::client::{
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::XdgToplevel,
        xdg_wm_base::{self, XdgWmBase},
    },
};

use crate::{harness::Compositor, rect};

#[derive(Default)]
pub(crate) struct ClientState {
    globals: Vec<(u32, String, u32)>,
    synced: bool,
    contrast: Vec<limen_material_manager_v1::Contrast>,
    /// The fill colour of every `contrast` event, as sent.
    fills: Vec<[u32; 3]>,
    capabilities: Vec<ext_background_effect_manager_v1::Capability>,
    /// The materials manager's events by name, in order.
    manager_events: Vec<&'static str>,
    /// Every `limen_material_manager_v1.capabilities`, as bits.
    material_capabilities: Vec<u32>,
}

/// A client connection driven from the test thread.
pub(crate) struct TestClient {
    pub(crate) conn: Connection,
    queue: EventQueue<ClientState>,
    pub(crate) qh: QueueHandle<ClientState>,
    registry: WlRegistry,
    state: ClientState,
}

impl TestClient {
    pub(crate) fn connect(compositor: &mut Compositor) -> Self {
        let stream = UnixStream::connect(&compositor.state.socket_path).expect("connecting");
        let conn = Connection::from_socket(stream).expect("wrapping the socket");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut client = Self {
            conn,
            queue,
            qh,
            registry,
            state: ClientState::default(),
        };
        client.roundtrip(compositor).expect("the first roundtrip");
        client
    }

    /// Sends everything, lets the compositor handle it, and reads what it
    /// sent back. Fails with the connection's error (a protocol error).
    pub(crate) fn roundtrip(&mut self, compositor: &mut Compositor) -> Result<(), String> {
        self.state.synced = false;
        self.conn.display().sync(&self.qh, ());
        let deadline = Instant::now() + crate::harness::TIMEOUT;
        while !self.state.synced {
            assert!(Instant::now() < deadline, "the compositor never answered");
            if let Err(err) = self.conn.flush() {
                return Err(format!("flush: {err}"));
            }
            compositor.dispatch(Duration::from_millis(5));
            if let Some(guard) = self.queue.prepare_read() {
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(format!("read: {e}")),
                }
            }
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|e| format!("dispatch: {e}"))?;
        }
        Ok(())
    }

    /// Binds the global of interface `I` at up to `version`.
    pub(crate) fn bind<I: Proxy + 'static>(&self, version: u32) -> I
    where
        ClientState: Dispatch<I, ()>,
    {
        let interface = I::interface().name;
        let (name, _, advertised) = self
            .state
            .globals
            .iter()
            .find(|(_, i, _)| i == interface)
            .unwrap_or_else(|| panic!("no global {interface}"));
        self.registry
            .bind(*name, version.min(*advertised), &self.qh, ())
    }
}

/// A toplevel with an app id, so the test finds its surface in the scene;
/// it never gets a buffer.
pub(crate) struct Toplevel {
    pub(crate) surface: WlSurface,
    _xdg: XdgSurface,
    _toplevel: XdgToplevel,
}

pub(crate) fn toplevel(
    client: &mut TestClient,
    compositor: &mut Compositor,
    app_id: &str,
) -> (Toplevel, ServerSurface) {
    let wl_compositor: WlCompositor = client.bind(6);
    let wm_base: XdgWmBase = client.bind(1);
    let surface = wl_compositor.create_surface(&client.qh, ());
    let xdg = wm_base.get_xdg_surface(&surface, &client.qh, ());
    let toplevel = xdg.get_toplevel(&client.qh, ());
    toplevel.set_app_id(app_id.to_string());
    surface.commit();
    client.roundtrip(compositor).unwrap();
    let server = compositor
        .state
        .scene
        .toplevels()
        .find(|n| n.app_id().as_deref() == Some(app_id))
        .expect("the toplevel is in the scene")
        .wl_surface()
        .clone();
    (
        Toplevel {
            surface,
            _xdg: xdg,
            _toplevel: toplevel,
        },
        server,
    )
}

fn shape(x: f64, y: f64, width: f64, height: f64, radii: [f64; 4]) -> Option<RoundedRect> {
    Some(RoundedRect {
        x,
        y,
        width,
        height,
        radii,
    })
}

/// Region requests take effect with the surface's commit, not before.
/// Coordinates and sizes are fixed point: fractions arrive as sent (to the
/// 1/256 of `wl_fixed`).
#[test]
fn regions_apply_on_commit() {
    let mut compositor = Compositor::start("materials-commit");
    let mut client = TestClient::connect(&mut compositor);
    let (window, server) = toplevel(&mut client, &mut compositor, "proto");
    let manager: LimenMaterialManagerV1 = client.bind(1);

    let materials = manager.get_surface_materials(&window.surface, &client.qh, ());
    let region = materials.get_region(&client.qh, ());
    region.set_rounded_rect(10.5, 20.25, 300.0, 39.75, 12.0, 12.0, 0.0, 6.5);
    region.set_opacity(0.75);
    region.set_blur(24.5);
    region.set_refraction(8.0, 16.25);
    region.set_frost(0.25);
    region.set_tint(0x1000_0000, 0x2000_0000, 0x3000_0000, 0xffff_ffff, 0.5);
    region.set_rim_light(0.75, 1.5);
    client.roundtrip(&mut compositor).unwrap();
    assert!(
        current_regions(&server).is_empty(),
        "applied before the commit"
    );

    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    let regions = current_regions(&server);
    assert_eq!(regions.len(), 1);
    let r: &MaterialRegion = &regions[0];
    assert_eq!(
        r.shape,
        shape(10.5, 20.25, 300.0, 39.75, [12.0, 12.0, 0.0, 6.5])
    );
    assert_eq!(r.opacity, 0.75);
    assert_eq!(r.blur, 24.5);
    assert_eq!(r.refraction, (8.0, 16.25));
    assert_eq!(r.frost, 0.25);
    assert_eq!(r.rim_light, (0.75, 1.5));
    assert!((r.tint.rgba[0] - 0.0625).abs() < 1e-6 && r.tint.rgba[3] == 1.0);
    assert_eq!(r.tint.amount, 0.5);

    // A change waits for the next commit too.
    region.set_blur(4.0);
    region.set_rounded_rect(0.0, 0.0, 50.0, 50.0, 0.0, 0.0, 0.0, 0.0);
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(current_regions(&server)[0].blur, 24.5);
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    let r = &current_regions(&server)[0];
    assert_eq!(r.blur, 4.0);
    assert_eq!(r.shape, shape(0.0, 0.0, 50.0, 50.0, [0.0; 4]));
    // The opacity stays.
    assert_eq!(r.opacity, 0.75);

    // A commit with nothing new keeps the regions.
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(current_regions(&server).len(), 1);
}

/// Regions keep their creation order; removing a region, or the materials
/// object, takes effect on commit; afterwards a new materials object may be
/// made.
#[test]
fn regions_are_ordered_and_removed_on_commit() {
    let mut compositor = Compositor::start("materials-remove");
    let mut client = TestClient::connect(&mut compositor);
    let (window, server) = toplevel(&mut client, &mut compositor, "proto");
    let manager: LimenMaterialManagerV1 = client.bind(1);

    let materials = manager.get_surface_materials(&window.surface, &client.qh, ());
    let first = materials.get_region(&client.qh, ());
    let second = materials.get_region(&client.qh, ());
    first.set_blur(1.0);
    second.set_blur(2.0);
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    let blurs: Vec<f64> = current_regions(&server).iter().map(|r| r.blur).collect();
    assert_eq!(
        blurs,
        [1.0, 2.0],
        "regions are bottom to top in creation order"
    );

    first.destroy();
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(
        current_regions(&server).len(),
        2,
        "removed before the commit"
    );
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    let blurs: Vec<f64> = current_regions(&server).iter().map(|r| r.blur).collect();
    assert_eq!(blurs, [2.0]);

    materials.destroy();
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(current_regions(&server).len(), 1);
    // The region is inert now: its requests change nothing.
    second.set_blur(9.0);
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    assert!(current_regions(&server).is_empty());

    // A new materials object is allowed once the old one is gone.
    let again = manager.get_surface_materials(&window.surface, &client.qh, ());
    let region = again.get_region(&client.qh, ());
    region.set_blur(3.0);
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(current_regions(&server)[0].blur, 3.0);
}

/// On a synchronized subsurface, regions apply with the parent's commit.
#[test]
fn synchronized_subsurface_applies_with_its_parent() {
    let mut compositor = Compositor::start("materials-subsurface");
    let mut client = TestClient::connect(&mut compositor);
    let (window, _) = toplevel(&mut client, &mut compositor, "proto");
    let wl_compositor: WlCompositor = client.bind(6);
    let subcompositor: WlSubcompositor = client.bind(1);
    let manager: LimenMaterialManagerV1 = client.bind(1);
    let child = wl_compositor.create_surface(&client.qh, ());
    let _subsurface = subcompositor.get_subsurface(&child, &window.surface, &client.qh, ());
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();

    let materials = manager.get_surface_materials(&child, &client.qh, ());
    let region = materials.get_region(&client.qh, ());
    region.set_blur(5.0);
    child.commit();
    client.roundtrip(&mut compositor).unwrap();

    let server_child = compositor_surface(&compositor, &child);
    assert!(
        current_regions(&server_child).is_empty(),
        "applied before the parent's commit"
    );
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(current_regions(&server_child)[0].blur, 5.0);
}

/// A fully transparent buffer of `width` x `height` (ARGB, all zero), for
/// a surface that shows only its glass.
pub(crate) fn transparent_buffer(client: &TestClient, width: i32, height: i32) -> WlBuffer {
    use std::os::fd::AsFd;
    let shm: WlShm = client.bind(1);
    let size = (width * height * 4) as u64;
    let fd = rustix::fs::memfd_create("glass", rustix::fs::MemfdFlags::CLOEXEC).expect("memfd");
    rustix::fs::ftruncate(&fd, size).expect("sizing the memfd");
    let pool = shm.create_pool(fd.as_fd(), size as i32, &client.qh, ());
    let buffer = pool.create_buffer(
        0,
        width,
        height,
        width * 4,
        wl_shm::Format::Argb8888,
        &client.qh,
        (),
    );
    pool.destroy();
    buffer
}

/// Groups (version 4): membership applies on commit with its fillet, a
/// destroyed group returns its members on the next commit, and leaving
/// with null works.
#[test]
fn groups_apply_on_commit() {
    let mut compositor = Compositor::start("materials-groups");
    let mut client = TestClient::connect(&mut compositor);
    let (window, server) = toplevel(&mut client, &mut compositor, "proto");
    let manager: LimenMaterialManagerV1 = client.bind(4);
    assert_eq!(manager.version(), 4, "limen advertises version 4");

    let materials = manager.get_surface_materials(&window.surface, &client.qh, ());
    let group = materials.get_group(&client.qh, ());
    let island = materials.get_region(&client.qh, ());
    let neck = materials.get_region(&client.qh, ());
    let alone = materials.get_region(&client.qh, ());
    island.set_group(Some(&group), 0.0);
    neck.set_group(Some(&group), 10.5);
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    let groups: Vec<_> = current_regions(&server)
        .iter()
        .map(|r| (r.group, r.fillet))
        .collect();
    let id = groups[0].0.expect("the island is a member");
    assert_eq!(groups, [(Some(id), 0.0), (Some(id), 10.5), (None, 0.0)]);

    neck.set_group(None, 0.0);
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(
        current_regions(&server)[1].group,
        Some(id),
        "before the commit"
    );
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(current_regions(&server)[1].group, None);

    group.destroy();
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(
        current_regions(&server)[0].group,
        Some(id),
        "before the commit"
    );
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    assert!(current_regions(&server).iter().all(|r| r.group.is_none()));
    let _ = alone;
}

/// A group of another surface's materials object is `invalid_group`; a
/// negative fillet is `invalid_value`.
#[test]
fn group_errors() {
    let mut compositor = Compositor::start("materials-group-errors");
    for cross in [true, false] {
        let mut client = TestClient::connect(&mut compositor);
        let wl_compositor: WlCompositor = client.bind(6);
        let manager: LimenMaterialManagerV1 = client.bind(4);
        let a = wl_compositor.create_surface(&client.qh, ());
        let b = wl_compositor.create_surface(&client.qh, ());
        let on_a = manager.get_surface_materials(&a, &client.qh, ());
        let on_b = manager.get_surface_materials(&b, &client.qh, ());
        let group = on_a.get_group(&client.qh, ());
        let region = on_b.get_region(&client.qh, ());
        if cross {
            region.set_group(Some(&group), 4.0);
        } else {
            let own = on_b.get_group(&client.qh, ());
            region.set_group(Some(&own), -1.0);
        }
        assert!(
            client.roundtrip(&mut compositor).is_err(),
            "no protocol error"
        );
        let error = client.conn.protocol_error().expect("a protocol error");
        assert_eq!(error.object_interface, "limen_material_region_v1");
        let expected = if cross {
            limen_material_region_v1::Error::InvalidGroup
        } else {
            limen_material_region_v1::Error::InvalidValue
        };
        assert_eq!(error.code, expected as u32);
    }
}

/// The server-side object of a client surface.
fn compositor_surface(compositor: &Compositor, surface: &WlSurface) -> ServerSurface {
    use smithay::reexports::wayland_server::Resource;
    let id = surface.id().protocol_id();
    let mut found = None;
    for node in compositor.state.scene.toplevels() {
        smithay::wayland::compositor::with_surface_tree_downward(
            node.wl_surface(),
            (),
            |_, _, _| smithay::wayland::compositor::TraversalAction::DoChildren(()),
            |s, _, _| {
                if s.id().protocol_id() == id {
                    found = Some(s.clone());
                }
            },
            |_, _, _| true,
        );
    }
    found.expect("the surface is in the scene")
}

/// The contrast event: once on binding, and again on every change, with the
/// colour every region is filled with in high contrast (sRGB #202020).
#[test]
fn contrast_is_announced_and_follows_the_setting() {
    let mut compositor = Compositor::start("materials-contrast");
    let mut client = TestClient::connect(&mut compositor);
    let _manager: LimenMaterialManagerV1 = client.bind(1);
    let _effects: ExtBackgroundEffectManagerV1 = client.bind(1);
    client.roundtrip(&mut compositor).unwrap();
    use limen_material_manager_v1::Contrast;
    assert_eq!(client.state.contrast, [Contrast::Normal]);
    assert_eq!(client.state.fills, [[0x2020_2020; 3]]);
    assert_eq!(
        client.state.capabilities,
        [ext_background_effect_manager_v1::Capability::Blur]
    );

    compositor.state.set_high_contrast(true);
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(client.state.contrast, [Contrast::Normal, Contrast::High]);
    assert_eq!(client.state.fills, [[0x2020_2020; 3]; 2]);
    // Blur behind third-party surfaces is withdrawn in high contrast.
    assert_eq!(
        client.state.capabilities.last(),
        Some(&ext_background_effect_manager_v1::Capability::empty())
    );
    // Setting the same mode again sends nothing.
    compositor.state.set_high_contrast(true);
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(client.state.contrast.len(), 2);

    // A client that binds while high contrast is on hears it at once.
    let mut late = TestClient::connect(&mut compositor);
    let _manager: LimenMaterialManagerV1 = late.bind(1);
    late.roundtrip(&mut compositor).unwrap();
    assert_eq!(late.state.contrast, [Contrast::High]);
    assert_eq!(late.state.fills, [[0x2020_2020; 3]]);
}

/// Version 2 (the sixth revision): `capabilities` once, before the first
/// `contrast`, with limen's optional features (nested popups); a client of
/// version 1 hears none and the rest as before.
#[test]
fn capabilities_come_before_the_contrast_at_version_2() {
    let mut compositor = Compositor::start("materials-capabilities");
    let mut client = TestClient::connect(&mut compositor);
    assert!(
        client
            .state
            .globals
            .iter()
            .any(|(_, i, v)| i == "limen_material_manager_v1"
                && *v == limen_protocols::materials::VERSION)
    );
    let manager: LimenMaterialManagerV1 = client.bind(2);
    assert_eq!(manager.version(), 2);
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(client.state.manager_events, ["capabilities", "contrast"]);
    assert_eq!(
        client.state.material_capabilities,
        [limen_material_manager_v1::Capabilities::NestedPopups.bits()]
    );
    // Changes of the contrast do not repeat it.
    compositor.state.set_high_contrast(true);
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(
        client.state.manager_events,
        ["capabilities", "contrast", "contrast"]
    );

    let mut old = TestClient::connect(&mut compositor);
    let _manager: LimenMaterialManagerV1 = old.bind(1);
    old.roundtrip(&mut compositor).unwrap();
    assert_eq!(old.state.manager_events, ["contrast"]);
    assert!(old.state.material_capabilities.is_empty());
}

/// Version 3: the backdrop's tone (saturation and vibrance, the luminance
/// range) is double-buffered like the rest of a region, starts at the values
/// that leave the backdrop as it is, and takes values beyond the
/// saturation's limit (the renderer clamps them); a saturation or vibrance
/// outside its valid range is a protocol error (the luminance range is two
/// grey levels, always valid).
#[test]
fn the_tone_applies_on_commit_at_version_3() {
    let mut compositor = Compositor::start("materials-tone");
    let mut client = TestClient::connect(&mut compositor);
    let (window, server) = toplevel(&mut client, &mut compositor, "proto");
    let manager: LimenMaterialManagerV1 = client.bind(3);
    assert_eq!(manager.version(), 3);
    let materials = manager.get_surface_materials(&window.surface, &client.qh, ());
    let region = materials.get_region(&client.qh, ());
    assert_eq!(region.version(), 3);
    region.set_blur(4.0);
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    let r = &current_regions(&server)[0];
    assert_eq!(r.saturation, (1.0, 0.0));
    assert_eq!(r.luminance_range, (0.0, 1.0));

    region.set_saturation(2.5, 0.25);
    region.set_luminance_range(0x2000_0000, 0x7705_4d63);
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(current_regions(&server)[0].saturation, (1.0, 0.0));
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    let r = &current_regions(&server)[0];
    assert_eq!(r.saturation, (2.5, 0.25));
    assert!((r.luminance_range.0 - 0.125).abs() < 1e-6);
    assert!((r.luminance_range.1 - 0.465).abs() < 1e-4);
    assert_eq!(r.blur, 4.0);

    // A floor above the ceiling is no error (it is drawn as the ceiling).
    region.set_luminance_range(u32::MAX, 0);
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(current_regions(&server)[0].luminance_range, (1.0, 0.0));

    let value_error = limen_material_region_v1::Error::InvalidValue as u32;
    type Case<'a> = &'a dyn Fn(&LimenMaterialRegionV1);
    let cases: [Case<'_>; 3] = [
        &|r| r.set_saturation(-0.25, 0.0),
        &|r| r.set_saturation(1.0, 1.5),
        &|r| r.set_saturation(1.0, -0.5),
    ];
    for act in cases {
        let mut client = TestClient::connect(&mut compositor);
        let wl_compositor: WlCompositor = client.bind(6);
        let manager: LimenMaterialManagerV1 = client.bind(3);
        let surface = wl_compositor.create_surface(&client.qh, ());
        let region = manager
            .get_surface_materials(&surface, &client.qh, ())
            .get_region(&client.qh, ());
        act(&region);
        assert!(
            client.roundtrip(&mut compositor).is_err(),
            "no protocol error"
        );
        let error = client.conn.protocol_error().expect("a protocol error");
        assert_eq!(error.object_interface, "limen_material_region_v1");
        assert_eq!(error.code, value_error);
    }
}

/// The `--high-contrast` option starts the compositor in high contrast.
#[test]
fn high_contrast_option() {
    let mut compositor =
        Compositor::start_with("materials-contrast-option", |o| o.high_contrast = true);
    let mut client = TestClient::connect(&mut compositor);
    let _manager: LimenMaterialManagerV1 = client.bind(1);
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(
        client.state.contrast,
        [limen_material_manager_v1::Contrast::High]
    );
}

/// Protocol errors: a second materials object, a negative size, values out
/// of range.
#[test]
fn protocol_errors() {
    let mut compositor = Compositor::start("materials-errors");

    let error_of =
        |compositor: &mut Compositor,
         act: &dyn Fn(&TestClient, &WlSurface, &LimenMaterialManagerV1)| {
            let mut client = TestClient::connect(compositor);
            let wl_compositor: WlCompositor = client.bind(6);
            let manager: LimenMaterialManagerV1 = client.bind(1);
            let surface = wl_compositor.create_surface(&client.qh, ());
            act(&client, &surface, &manager);
            assert!(client.roundtrip(compositor).is_err(), "no protocol error");
            let error = client.conn.protocol_error().expect("a protocol error");
            (error.object_interface.to_string(), error.code)
        };

    let (interface, code) = error_of(&mut compositor, &|c, s, m| {
        m.get_surface_materials(s, &c.qh, ());
        m.get_surface_materials(s, &c.qh, ());
    });
    assert_eq!(interface, "limen_material_manager_v1");
    assert_eq!(code, limen_material_manager_v1::Error::AlreadyExists as u32);

    let shape_error = limen_material_region_v1::Error::InvalidShape as u32;
    let value_error = limen_material_region_v1::Error::InvalidValue as u32;
    type Case<'a> = (&'a dyn Fn(&LimenMaterialRegionV1), u32);
    let region_cases: [Case<'_>; 8] = [
        (
            &|r| r.set_rounded_rect(0.0, 0.0, -1.0, 10.0, 0.0, 0.0, 0.0, 0.0),
            shape_error,
        ),
        (
            &|r| r.set_rounded_rect(0.0, 0.0, 10.0, -0.25, 0.0, 0.0, 0.0, 0.0),
            shape_error,
        ),
        (
            &|r| r.set_rounded_rect(0.0, 0.0, 10.0, 10.0, 0.0, -2.0, 0.0, 0.0),
            shape_error,
        ),
        (&|r| r.set_opacity(1.25), value_error),
        (&|r| r.set_blur(-1.0), value_error),
        (&|r| r.set_frost(1.5), value_error),
        (&|r| r.set_tint(0, 0, 0, 0, -0.25), value_error),
        (&|r| r.set_rim_light(0.5, -1.0), value_error),
    ];
    for (act, expected) in region_cases {
        let (interface, code) = error_of(&mut compositor, &|c, s, m| {
            let region = m.get_surface_materials(s, &c.qh, ()).get_region(&c.qh, ());
            act(&region);
        });
        assert_eq!(interface, "limen_material_region_v1");
        assert_eq!(code, expected);
    }
}

/// When the wl_surface goes away, its materials object and regions become
/// inert: requests on them are no errors and change nothing.
#[test]
fn regions_of_a_destroyed_surface_are_inert() {
    let mut compositor = Compositor::start("materials-inert");
    let mut client = TestClient::connect(&mut compositor);
    let wl_compositor: WlCompositor = client.bind(6);
    let manager: LimenMaterialManagerV1 = client.bind(1);
    let surface = wl_compositor.create_surface(&client.qh, ());
    let materials = manager.get_surface_materials(&surface, &client.qh, ());
    let region = materials.get_region(&client.qh, ());
    region.set_blur(3.0);
    surface.commit();
    client.roundtrip(&mut compositor).unwrap();

    surface.destroy();
    client.roundtrip(&mut compositor).unwrap();
    region.set_blur(5.0);
    region.set_rounded_rect(0.0, 0.0, 10.0, 10.0, 0.0, 0.0, 0.0, 0.0);
    region.set_opacity(0.5);
    let _another = materials.get_region(&client.qh, ());
    region.destroy();
    materials.destroy();
    client
        .roundtrip(&mut compositor)
        .expect("requests on inert objects are allowed");
}

/// ext-background-effect: the blur region is double-buffered too, and a
/// second object for one surface is an error.
#[test]
fn background_effect_region_applies_on_commit() {
    let mut compositor = Compositor::start("materials-effect");
    let mut client = TestClient::connect(&mut compositor);
    let (window, server) = toplevel(&mut client, &mut compositor, "proto");
    let wl_compositor: WlCompositor = client.bind(6);
    let manager: ExtBackgroundEffectManagerV1 = client.bind(1);
    let effect = manager.get_background_effect(&window.surface, &client.qh, ());
    let region: WlRegion = wl_compositor.create_region(&client.qh, ());
    region.add(0, 0, 100, 50);
    region.add(50, 0, 100, 50);
    region.subtract(0, 0, 10, 10);
    effect.set_blur_region(Some(&region));
    region.destroy();
    client.roundtrip(&mut compositor).unwrap();
    assert!(current_background_blur(&server).is_empty());

    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    let rects = current_background_blur(&server);
    let area: i32 = rects.iter().map(|r| r.size.w * r.size.h).sum();
    assert_eq!(area, 150 * 50 - 10 * 10);
    assert!(rects.iter().all(|r| !r.overlaps(rect(0, 0, 10, 10))));

    effect.set_blur_region(None);
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    assert!(current_background_blur(&server).is_empty());

    let _second = manager.get_background_effect(&window.surface, &client.qh, ());
    assert!(client.roundtrip(&mut compositor).is_err());
    let error = client.conn.protocol_error().expect("a protocol error");
    assert_eq!(
        error.code,
        ext_background_effect_manager_v1::Error::BackgroundEffectExists as u32
    );
}

impl Dispatch<WlRegistry, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            state.globals.push((name, interface, version));
        }
    }
}

impl Dispatch<WlCallback, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.synced = true;
        }
    }
}

impl Dispatch<LimenMaterialManagerV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &LimenMaterialManagerV1,
        event: limen_material_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            limen_material_manager_v1::Event::Contrast {
                contrast: WEnum::Value(contrast),
                fill_red,
                fill_green,
                fill_blue,
            } => {
                state.manager_events.push("contrast");
                state.contrast.push(contrast);
                state.fills.push([fill_red, fill_green, fill_blue]);
            }
            limen_material_manager_v1::Event::Capabilities { capabilities } => {
                state.manager_events.push("capabilities");
                state.material_capabilities.push(u32::from(capabilities));
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtBackgroundEffectManagerV1,
        event: ext_background_effect_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_background_effect_manager_v1::Event::Capabilities {
            flags: WEnum::Value(flags),
        } = event
        {
            state.capabilities.push(flags);
        }
    }
}

impl Dispatch<XdgWmBase, ()> for ClientState {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for ClientState {
    fn event(
        _: &mut Self,
        xdg: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
        }
    }
}

wayland_client::delegate_noop!(ClientState: ignore WlCompositor);
wayland_client::delegate_noop!(ClientState: ignore WlSurface);
wayland_client::delegate_noop!(ClientState: ignore WlRegion);
wayland_client::delegate_noop!(ClientState: ignore WlSubcompositor);
wayland_client::delegate_noop!(ClientState: ignore WlSubsurface);
wayland_client::delegate_noop!(ClientState: ignore XdgToplevel);
wayland_client::delegate_noop!(ClientState: LimenSurfaceMaterialsV1);
wayland_client::delegate_noop!(ClientState: LimenMaterialRegionV1);
wayland_client::delegate_noop!(ClientState: LimenMaterialGroupV1);
wayland_client::delegate_noop!(ClientState: ignore WlShm);
wayland_client::delegate_noop!(ClientState: ignore WlShmPool);
wayland_client::delegate_noop!(ClientState: ignore WlBuffer);
wayland_client::delegate_noop!(ClientState: ExtBackgroundEffectSurfaceV1);
