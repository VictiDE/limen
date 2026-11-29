//! Buffer ages above 1 and the damage cases a review found untested:
//! every scene here runs on a simulated swapchain of three
//! images (`Limen::headless_swapchain`), as the DRM backend's scan-out
//! images go round, so each frame is drawn into an image that holds a
//! frame two or three frames old; with the damage check on, every frame's
//! working image and output image are compared byte for byte with a full
//! repaint (`render::verify`). The whole suite can run so too
//! (`LIMEN_TEST_SWAPCHAIN=3 LIMEN_VERIFY_DAMAGE=1`).

use limen::output::OutputSpec;

use crate::{
    scenes::{self, Scene},
    support::wm::Property,
};

const SIZE: &str = "640x360";

/// The scene on three images, every frame checked; the frames so far.
fn three_images(mut scene: Scene) -> Scene {
    scene.c.state.renderer.verify_damage = true;
    scene.c.state.headless_swapchain(3);
    scene.c.settle();
    scene
}

/// `n` frames of the scene's change, each checked; returns how many were
/// rendered.
fn frames(scene: &mut Scene, n: u32) -> u64 {
    let rendered = scene.c.state.stats.rendered;
    let verified = scene.c.state.renderer.verified_frames;
    for _ in 0..n {
        scene.frame();
    }
    let rendered = scene.c.state.stats.rendered - rendered;
    assert_eq!(
        scene.c.state.renderer.verified_frames - verified,
        rendered,
        "every frame checked"
    );
    rendered
}

fn output(scene: &Scene) -> smithay::output::Output {
    scene.c.state.scene.outputs()[0].clone()
}

#[test]
fn every_age_of_three_images() {
    for mut scene in [
        three_images(scenes::desktop("ages-blink", SIZE, true, true)),
        three_images(scenes::spring("ages-spring", SIZE)),
        three_images(scenes::glass_frames("ages-glass-frames", SIZE)),
        three_images(scenes::overview("ages-overview", SIZE)),
    ] {
        assert!(frames(&mut scene, 12) >= 10);
    }
}

#[test]
fn a_failed_present_and_a_frame_off_the_swapchain() {
    let mut scene = three_images(scenes::desktop("ages-failed", SIZE, true, true));
    frames(&mut scene, 4);
    // A present that fails (a DRM commit): its image counts as drawn, the
    // next frame paints in full.
    let o = output(&scene);
    scene
        .c
        .state
        .backend
        .as_headless_mut()
        .unwrap()
        .fail_next_present(&o);
    frames(&mut scene, 5);
    // A frame drawn into an image outside the swapchain (the DRM
    // backend's off-screen fallback): its damage is carried into the next
    // frame of the swapchain, which never got it. Before, it took a
    // history entry of its own and the image of age 3 got the wrong two
    // (seen with a moving window, whose frames damage different places).
    let mut scene = three_images(scenes::spring("ages-offscreen", SIZE));
    frames(&mut scene, 4);
    let o = output(&scene);
    for _ in 0..3 {
        let gpu = std::sync::Arc::clone(&scene.c.state.renderer.gpu);
        scene
            .c
            .state
            .backend
            .as_headless_mut()
            .unwrap()
            .draw_next_offscreen(&gpu, &o);
        frames(&mut scene, 4);
    }
}

#[test]
fn scale_transform_and_mode_changes() {
    let mut scene = three_images(scenes::desktop("ages-output-changes", SIZE, true, true));
    let name = output(&scene).name();
    let specs = [
        "640x360@2",
        "640x360@1.25",
        "640x360:transform=90",
        "800x450@1.5:transform=flipped-180",
        "640x360",
    ];
    for spec in specs {
        let spec: OutputSpec = limen::output::spec::parse_list(spec).unwrap().remove(0);
        scene
            .c
            .state
            .headless_reconfigure(&name, spec)
            .expect("reconfiguring the output");
        frames(&mut scene, 4);
    }
}

#[test]
fn hotplug_a_resume_and_the_lock() {
    let mut scene = three_images(scenes::desktop("ages-hotplug", SIZE, true, true));
    // Unplugged and plugged again at another size.
    scene.c.state.headless_unplug();
    scene.c.run_for(std::time::Duration::from_millis(20));
    scene.c.state.headless_plug((800, 450));
    frames(&mut scene, 4);
    // Another monitor comes and goes.
    let spec = limen::output::spec::parse_list("320x200+800+0")
        .unwrap()
        .remove(0);
    let extra = scene.c.state.headless_add_output(spec).unwrap();
    frames(&mut scene, 3);
    scene.c.state.headless_remove_output(&extra.name()).unwrap();
    frames(&mut scene, 3);
    // What a VT resume does to the composed state (the next frame in full,
    // into images that keep their ages)...
    scene.c.state.backend.reset_damage();
    frames(&mut scene, 4);
    // ...and what the lock does when it begins and ends (`forget_frames`).
    scene.c.state.backend.forget_frames();
    frames(&mut scene, 4);
}

/// Opacity and a rounded clip animated by a spring to their resting
/// values: the last frames, where the values come to rest exactly, are
/// repainted where they change, and the frame after rest changes nothing.
#[test]
fn opacity_and_clip_animations_end_exactly_at_rest() {
    let mut scene = three_images(scenes::desktop("ages-at-rest", SIZE, true, false));
    let request = |scene: &mut Scene, op: scenes::NodeOp| {
        scene.objects.borrow_mut().ops.push(op);
        scene.c.wm(scene.wm).request_update();
    };
    request(
        &mut scene,
        Box::new(|nodes| {
            let node = &nodes["doc1"];
            node.set_motion_instant(Property::all());
            node.set_opacity(0.3);
            node.set_clip(10, 10, 120, 90, 20.0, 20.0, 20.0, 20.0);
        }),
    );
    scene.c.run_for(std::time::Duration::from_millis(30));
    scene.advance();
    request(
        &mut scene,
        Box::new(|nodes| {
            let node = &nodes["doc1"];
            node.set_motion_spring(Property::Opacity | Property::Clip, 300.0, 1.0);
            node.set_opacity(1.0);
            node.set_clip(0, 0, 0, 0, 0.0, 0.0, 0.0, 0.0);
        }),
    );
    scene.c.run_for(std::time::Duration::from_millis(30));
    let verified = scene.c.state.renderer.verified_frames;
    let mut steps = 0;
    while scene.c.state.scene.is_moving() {
        assert!(steps < 600, "the spring never came to rest");
        scene.c.step(scenes::FRAME);
        steps += 1;
    }
    assert!(steps > 5, "{steps} frames of motion");
    // At rest: one more frame changes nothing.
    let rendered = scene.c.state.stats.rendered;
    scene.c.step(scenes::FRAME);
    scene.c.settle();
    assert_eq!(scene.c.state.stats.rendered, rendered, "nothing moved");
    assert!(scene.c.state.renderer.verified_frames > verified + 5);
}
