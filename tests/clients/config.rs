//! `limen.toml`: read at start and applied again when it changes.

use std::time::Duration;

use crate::{client::TestClient, harness::Compositor};

fn write(dir: &std::path::Path, text: &str) {
    // Written aside and renamed in, as editors do.
    let tmp = dir.join(".limen.toml.tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::rename(&tmp, dir.join("limen.toml")).unwrap();
}

#[test]
fn settings_apply_at_start_and_live() {
    let dir = std::env::temp_dir().join(format!("limen-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write(
        &dir,
        r#"
        [input.keyboard]
        layout = "de"
        repeat_delay = 250
        repeat_rate = 30
        [cursor]
        theme = "Adwaita"
        size = 32
        [motion]
        enabled = false
        [render]
        max_blur_radius = 4
        [[output]]
        name = "HEADLESS-1"
        scale = 1.5
        "#,
    );
    let mut c = Compositor::start_with("config", |o| {
        o.fallback_placement = true;
        o.clients.config.dir = Some(dir.clone());
    });
    assert_eq!(
        c.state.backend.output().current_scale().fractional_scale(),
        1.5
    );
    assert_eq!(c.state.scene.output_area().size.w, 853);
    assert_eq!(c.state.clients.cursor.size(), 32);
    assert_eq!(c.state.renderer.max_blur_sigma, Some(4.0));
    assert_eq!(
        limen::motion::Motion::default(),
        limen::motion::Motion::Instant
    );
    let mut client = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = client.seat();
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.has("repeat-info 30 250"),
        "{:?}",
        client.state.log
    );
    let keyboard = c.state.seat.get_keyboard().unwrap();
    let layout = keyboard.with_xkb_state(&mut c.state, |ctx| {
        let xkb = ctx.xkb().lock().unwrap();
        // SAFETY: the keymap does not outlive the lock.
        let keymap = unsafe { xkb.keymap() };
        keymap.layout_get_name(0).to_string()
    });
    assert!(layout.contains("German"), "{layout}");

    // A change applies while running.
    write(
        &dir,
        r#"
        [input.keyboard]
        repeat_delay = 300
        repeat_rate = 40
        [[output]]
        name = "HEADLESS-1"
        scale = 2.0
        "#,
    );
    c.run_until("the new settings", |c| {
        c.state.backend.output().current_scale().fractional_scale() == 2.0
    });
    assert_eq!(c.state.scene.output_area().size.w, 640);
    assert_eq!(c.state.clients.cursor.size(), 24);
    assert_eq!(c.state.renderer.max_blur_sigma, None);
    client.pump_until(&mut c, "the new repeat", |s, _| s.has("repeat-info 40 300"));

    // An invalid file keeps the last good settings.
    write(&dir, "[[output]]\nname = \"HEADLESS-1\"\nscale = 9\n");
    c.run_for(Duration::from_millis(400));
    assert_eq!(
        c.state.backend.output().current_scale().fractional_scale(),
        2.0
    );
    drop(c);
    let _ = std::fs::remove_dir_all(&dir);
}
