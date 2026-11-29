//! Glass with dmabuf surfaces: the same scenes as the picture tests, with
//! every buffer of the stub client a dmabuf in GPU memory (`--dmabuf`), so
//! the backdrop the glass blurs and refracts is a dmabuf surface, and the
//! regions belong to a transparent dmabuf surface. The pictures must equal
//! the shm ones from the same GPU.
//!
//! dmabufs need a GPU: on lavapipe (the default) the tests say so and pass;
//! run them with `LIMEN_TEST_GPU=hardware`.

use limen::render::capture::RgbaImage;

use crate::{
    harness::software_gpu,
    pictures::{
        check_fractional_regions_and_region_opacity, panels_scene, stripes_scene_with_client_args,
    },
};

fn skip(test: &str) -> bool {
    if software_gpu() {
        crate::support::skip::gpu(test, "dmabufs need a GPU; run with LIMEN_TEST_GPU=hardware");
        return true;
    }
    false
}

fn worst_difference(a: &RgbaImage, b: &RgbaImage) -> u8 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    a.pixels
        .iter()
        .zip(&b.pixels)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0)
}

/// Blur, rounded corners, refraction and tint over the stripes and colour
/// blocks.
#[test]
fn glass_over_dmabuf_stripes_matches_shm() {
    if skip("glass_over_dmabuf_stripes_matches_shm") {
        return;
    }
    let dmabuf = stripes_scene_with_client_args("glass-dmabuf-stripes", false, &["--dmabuf"]);
    assert!(dmabuf.state.dmabuf_available());
    let imports = dmabuf
        .state
        .renderer
        .dmabuf
        .as_ref()
        .map_or(0, |i| i.imports());
    assert!(imports >= 2, "{imports} dmabufs imported");
    let dmabuf_frame = dmabuf.frame();
    dmabuf.save(&dmabuf_frame, "frame");
    drop(dmabuf);

    let shm = stripes_scene_with_client_args("glass-dmabuf-stripes-shm", false, &[]);
    let worst = worst_difference(&dmabuf_frame, &shm.frame());
    assert!(
        worst <= 1,
        "glass over dmabufs differs from shm by up to {worst}"
    );
}

/// Refraction, frost, rim light and glass on glass (two captures) over the
/// showcase picture.
#[test]
fn glass_panels_on_dmabufs_match_shm() {
    if skip("glass_panels_on_dmabufs_match_shm") {
        return;
    }
    let dmabuf = panels_scene("glass-dmabuf-panels", &["--dmabuf"]);
    assert!(dmabuf.state.renderer.material_stats().captures >= 2);
    let dmabuf_frame = dmabuf.frame();
    dmabuf.save(&dmabuf_frame, "frame");
    drop(dmabuf);

    let shm = panels_scene("glass-dmabuf-panels-shm", &[]);
    let worst = worst_difference(&dmabuf_frame, &shm.frame());
    assert!(
        worst <= 1,
        "glass panels on dmabufs differ from shm by up to {worst}"
    );
}

/// Fractional region shapes and region opacity on a transparent dmabuf
/// surface over a dmabuf backdrop: the same exact mixes as with shm.
#[test]
fn fractional_regions_and_region_opacity_on_dmabufs() {
    if skip("fractional_regions_and_region_opacity_on_dmabufs") {
        return;
    }
    check_fractional_regions_and_region_opacity("glass-dmabuf-fixed-opacity", &["--dmabuf"]);
}
