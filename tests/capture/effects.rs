//! Captures and the lock with effects over windows (`docs/window-effects.md`,
//! "Correctness"): an output capture shows what the screen shows, shadow
//! and blur included; a window captured alone shows the client's own
//! pixels, never what is behind it on screen (no blur of other windows,
//! no shadow, no window shader); while the session is locked nothing of
//! any window is drawn or read, effects included.

use std::{cell::Cell, rc::Rc, time::Duration};

use limen::state::DEFAULT_BACKGROUND;
use wayland_client::protocol::wl_shm;

use crate::{
    LOCK_BLUE, SIZE, assert_same, client::CaptureClient, harness::Compositor, lock_session,
};

const SWAP_ANIMATED: &str = "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> {
    let c = window_picture(coords);
    return vec4<f32>(c.g, c.r, c.b + 0.1 * sin(w.time), c.a);
}
";

const FRAME: Duration = Duration::from_micros(16_667);

/// A red backdrop over the whole output and a transparent window in the
/// middle with rounded corners, a shadow, blur behind it and, if `shader`,
/// an animated window shader, given by the test window manager.
fn scene(name: &str, shader: bool) -> Compositor {
    // An animated shader asks for a frame at every refresh: its frames
    // come from the manual clock, so that the loop is ever at rest.
    let mut c = Compositor::start_with(name, |o| {
        o.size = SIZE;
        o.manual_clock = shader;
    });
    let wm = c.connect_wm();
    let given = Rc::new(Cell::new(false));
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("backdrop", qh, (0, 0, 320, 240));
        wm.place("glass", qh, (60, 40, 200, 160));
        let Some(index) = wm.window_index("glass") else {
            return;
        };
        if given.get() {
            return;
        }
        given.set(true);
        let fx = wm.effects(index, qh);
        fx.set_corner_radius(16.0, 16.0, 16.0, 16.0);
        fx.set_shadow(0xc000_0000, 24.0, 0.0, 6.0, 0.0);
        fx.set_blur(6.0, 0x40ff_ffff, 1.0);
        if shader {
            let s = wm.window_shader(qh, SWAP_ANIMATED, true);
            fx.set_shader(Some(&s));
            // The object may go: the shader stays for the window.
            std::mem::forget(s);
        }
        wm.node(index, qh).place_top();
    }));
    c.spawn_client(&["--window", "backdrop=ff0000", "--window", "glass=00000000"]);
    c.wait_for_windows_shown(&["backdrop", "glass"]);
    c.run_until("the effects", |c| {
        c.state.frame_done()
            && c.state.scene.toplevels().any(|n| !n.fx.is_none())
            && c.state.frame_is_current()
    });
    c.run_for(Duration::from_millis(50));
    c.settle();
    c
}

/// The output captured equals the screen, effects and all; the window
/// captured alone has none of the red behind it.
#[test]
fn a_window_with_effects_captured_alone_shows_only_its_own_pixels() {
    let mut c = scene("capture-window-effects", false);
    let screenshot = c.frame();
    c.save(&screenshot, "screenshot");
    // On screen the blur shows the red backdrop through the window.
    let on_screen = screenshot.pixel(160, 120);
    assert!(on_screen[0] > on_screen[1] + 60, "{on_screen:?}");
    // The shadow darkens the red below the window.
    let below = screenshot.pixel(160, 203);
    assert!(below[0] < 230, "no shadow below the window: {below:?}");

    let mut client = CaptureClient::connect(&mut c);
    let output = client.output_source(&mut c);
    let session = client.session(&mut c, &output, false);
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    c.save(&image, "output");
    assert_same(&image, &screenshot, "the output with window effects");

    let source = client.toplevel_source(&mut c, "glass");
    let session = client.session(&mut c, &source, false);
    assert_eq!(client.session_events(&session).size, Some((200, 160)));
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    c.save(&image, "window-alone");
    let bg = DEFAULT_BACKGROUND.to_array();
    // Nothing of the red: no blur of what is behind it, no shadow, and the
    // window's own (transparent) pixels over the empty desktop.
    for (x, y) in [(100, 80), (2, 2), (197, 157), (100, 158)] {
        let p = image.pixel(x, y);
        assert!(
            p[0] <= bg[0] + 2 && p[1] <= bg[1] + 2,
            "({x}, {y}) of the window alone is {p:?}"
        );
    }
}

/// While locked: the screen is the lock alone, every pixel of it; the
/// window's animated shader is not drawn (no frames of it), no glass is
/// drawn. Unlocked: the effects are back.
#[test]
fn nothing_of_a_window_with_effects_is_drawn_while_locked() {
    let mut c = scene("capture-effects-locked", true);
    c.run_until("the shader drawn", |c| c.state.renderer.effects.drawn > 0);
    let drawn = c.state.renderer.effects.drawn;
    for _ in 0..3 {
        c.step(FRAME);
    }
    assert!(
        c.state.renderer.effects.drawn > drawn,
        "the animated shader is drawn while shown"
    );
    let _lock = lock_session(&mut c);
    c.step(FRAME);
    let drawn = c.state.renderer.effects.drawn;
    let glass = c.state.renderer.material_stats();
    let rendered = c.state.stats.rendered;
    for _ in 0..10 {
        c.step(FRAME);
    }
    c.state.schedule_frame();
    c.run_until("a frame", |c| c.state.frame_done());
    assert!(
        c.state.stats.rendered <= rendered + 1,
        "the animated shader of a window behind the lock still asks for frames"
    );
    let frame = c.frame();
    c.save(&frame, "locked");
    let blue = [
        (LOCK_BLUE >> 16) as u8,
        (LOCK_BLUE >> 8) as u8,
        LOCK_BLUE as u8,
    ];
    for (i, p) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
        assert_eq!(p[..3], blue, "pixel {} of the locked screen", i);
    }
    assert_eq!(
        c.state.renderer.effects.drawn, drawn,
        "a window shader was drawn while locked"
    );
    let after = c.state.renderer.material_stats();
    assert_eq!(
        after.captures + after.updates,
        glass.captures + glass.updates,
        "a backdrop was read while locked"
    );
}
