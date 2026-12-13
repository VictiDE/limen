//! Material shaders (`limen_materials_v1` versions 5 and 6) and trust: a client
//! in a sandbox (a security context, as Flatpak makes one) is answered
//! `failed`, never a protocol error, and its regions keep the built-in
//! glass; an ordinary client's shader is made.

use std::os::fd::AsFd;

use limen_protocols::materials::client::{
    limen_material_manager_v1::{self, LimenMaterialManagerV1},
    limen_material_region_v1::LimenMaterialRegionV1,
    limen_material_shader_v1::{self, LimenMaterialShaderV1},
    limen_surface_materials_v1::LimenSurfaceMaterialsV1,
};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};

use crate::{
    client::{ClientState, TestClient},
    harness::Compositor,
    shell::sandboxed_client,
};

const INVERT: &str = "fn material(m: MaterialIn) -> vec4<f32> {
    return vec4<f32>(vec3<f32>(1.0) - backdrop(m.position).rgb, 1.0);
}
";

/// Makes a shader from `source` through a memfd, numbered `n` in the log.
fn create(client: &TestClient, source: &str, n: u32) -> LimenMaterialShaderV1 {
    let manager: LimenMaterialManagerV1 = client.bind(5);
    let fd = rustix::fs::memfd_create("shader", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    rustix::io::write(&fd, source.as_bytes()).unwrap();
    manager.create_shader(
        "invert.wgsl".into(),
        fd.as_fd(),
        source.len() as u32,
        limen_material_manager_v1::ShaderFlags::None,
        &client.qh,
        n,
    )
}

#[test]
fn a_sandboxed_client_s_shader_is_refused() {
    let mut c = Compositor::start_fallback("material-shader-sandbox");
    let mut ordinary = TestClient::connect(&mut c);
    let _ours = create(&ordinary, INVERT, 1);
    ordinary.roundtrip(&mut c).unwrap();
    assert!(
        ordinary.state.has("shader 1 ready"),
        "{:?}",
        ordinary.state.log
    );

    let (mut app, _close) = sandboxed_client(&mut c, &mut ordinary);
    // The global is there for it, at its version, as for anyone.
    assert!(app.has_global("limen_material_manager_v1"));
    let _theirs = create(&app, INVERT, 2);
    app.roundtrip(&mut c).unwrap();
    let refused = app.state.with_prefix("shader 2 failed");
    assert_eq!(refused.len(), 1, "{:?}", app.state.log);
    assert!(refused[0].contains("sandboxed"), "{refused:?}");
    assert!(!app.state.has("shader 2 ready"));
    // Still connected, and still able to use materials.
    app.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.renderer.material_programs(), 1);
}

/// A source that is not a regular file (a pipe could keep limen waiting
/// on the client) is refused, as is a size beyond the limit.
#[test]
fn a_source_must_be_a_file_of_at_most_64_kib() {
    let mut c = Compositor::start_fallback("material-shader-source");
    let mut client = TestClient::connect(&mut c);
    let manager: LimenMaterialManagerV1 = client.bind(5);
    let (read, _write) = rustix::pipe::pipe().unwrap();
    let piped = manager.create_shader(
        "pipe.wgsl".into(),
        read.as_fd(),
        10,
        limen_material_manager_v1::ShaderFlags::None,
        &client.qh,
        1,
    );
    let fd = rustix::fs::memfd_create("shader", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    rustix::fs::ftruncate(&fd, 70_000).unwrap();
    let large = manager.create_shader(
        "large.wgsl".into(),
        fd.as_fd(),
        70_000,
        limen_material_manager_v1::ShaderFlags::None,
        &client.qh,
        2,
    );
    client.roundtrip(&mut c).unwrap();
    let log = client.state.log.clone();
    assert!(
        client.state.with_prefix("shader 1 failed")[0].contains("file or a memfd"),
        "{log:?}"
    );
    assert!(
        client.state.with_prefix("shader 2 failed")[0].contains("at most"),
        "{log:?}"
    );
    // Objects count while they live, failed or not: these two go first.
    piped.destroy();
    large.destroy();
    // Sixteen at most per client: the seventeenth is refused.
    let made: Vec<_> = (10..27).map(|n| create(&client, INVERT, n)).collect();
    client.roundtrip(&mut c).unwrap();
    let log = client.state.log.clone();
    assert_eq!(
        client.state.with_prefix("shader 26 failed").len(),
        1,
        "{log:?}"
    );
    assert_eq!(
        (10..26)
            .filter(|n| client.state.has(&format!("shader {n} ready")))
            .count(),
        16
    );
    drop(made);
}

impl Dispatch<LimenMaterialShaderV1, u32> for ClientState {
    fn event(
        state: &mut Self,
        _: &LimenMaterialShaderV1,
        event: limen_material_shader_v1::Event,
        n: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            limen_material_shader_v1::Event::Ready => state.log.push(format!("shader {n} ready")),
            limen_material_shader_v1::Event::Failed { message } => {
                state.log.push(format!("shader {n} failed {message}"))
            }
            _ => {}
        }
    }
}

delegate_noop!(ClientState: ignore LimenMaterialManagerV1);
delegate_noop!(ClientState: LimenSurfaceMaterialsV1);
delegate_noop!(ClientState: LimenMaterialRegionV1);

fn write_config(dir: &std::path::Path, text: &str) {
    // Written aside and renamed in, as editors do.
    let tmp = dir.join(".limen.toml.tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::rename(&tmp, dir.join("limen.toml")).unwrap();
}

/// The version of the material manager `client` was shown.
fn manager_version(client: &TestClient) -> Vec<u32> {
    client
        .state
        .globals
        .iter()
        .filter(|(_, i, _)| i == "limen_material_manager_v1")
        .map(|(_, _, v)| *v)
        .collect()
}

/// `limen.toml` `[render] material_shaders = false`: clients are shown the
/// manager at version 4 (no shaders: a well-behaved client does not try),
/// a client that bound version 5 or 6 is answered `failed`, never a protocol
/// error, and shaders in use stop; live, both ways.
#[test]
fn material_shaders_can_be_forbidden_in_the_settings() {
    let dir = std::env::temp_dir().join(format!("limen-shaders-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_config(&dir, "[render]\nmaterial_shaders = false\n");
    let mut c = Compositor::start_with("material-shaders-off", |o| {
        o.fallback_placement = true;
        o.clients.config.dir = Some(dir.clone());
    });
    assert!(!c.state.material_shaders_allowed());
    let mut early = TestClient::connect(&mut c);
    assert_eq!(manager_version(&early), [4]);

    // Allowed again, live: a new client sees the manager's own version
    // (6 and up: paced shaders) and makes one.
    write_config(&dir, "[render]\nmaterial_shaders = true\n");
    c.run_until("shaders allowed", |c| c.state.material_shaders_allowed());
    let mut client = TestClient::connect(&mut c);
    assert_eq!(
        manager_version(&client),
        [limen_protocols::materials::VERSION]
    );
    const { assert!(limen_protocols::materials::VERSION >= 6) };
    let _shader = create(&client, INVERT, 1);
    client.roundtrip(&mut c).unwrap();
    assert!(client.state.has("shader 1 ready"), "{:?}", client.state.log);
    assert_eq!(c.state.renderer.material_programs(), 1);
    // The client that came while they were off keeps version 4.
    early.roundtrip(&mut c).unwrap();
    assert_eq!(manager_version(&early), [4]);

    // Forbidden again, live: the shader in use stops, a new one is
    // refused, the client stays connected.
    write_config(&dir, "[render]\nmaterial_shaders = false\n");
    c.run_until("shaders forbidden", |c| !c.state.material_shaders_allowed());
    client.roundtrip(&mut c).unwrap();
    let stopped = client.state.with_prefix("shader 1 failed");
    assert_eq!(stopped.len(), 1, "{:?}", client.state.log);
    assert!(stopped[0].contains("turned off"), "{stopped:?}");
    assert_eq!(c.state.renderer.material_programs(), 0);
    let _refused = create(&client, INVERT, 2);
    client.roundtrip(&mut c).unwrap();
    let refused = client.state.with_prefix("shader 2 failed");
    assert_eq!(refused.len(), 1, "{:?}", client.state.log);
    assert!(
        refused[0].contains("material_shaders = false"),
        "{refused:?}"
    );
    assert!(!client.state.has("shader 2 ready"));
    client.roundtrip(&mut c).unwrap();
    std::fs::remove_dir_all(&dir).ok();
}
