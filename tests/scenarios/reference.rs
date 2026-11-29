//! Reference pictures: `tests/references/<name>.png`, compared with a
//! tolerance.
//!
//! Set `LIMEN_UPDATE_REFERENCES=1` to write the current frames as the new
//! references instead of comparing. References are made with lavapipe; a
//! hardware GPU should still match within the tolerance.

use std::path::PathBuf;

use limen::render::capture::RgbaImage;

use crate::harness::artifacts_dir;

/// How much a picture may differ from its reference.
#[derive(Debug, Clone, Copy)]
pub struct Tolerance {
    /// Largest difference per channel that still counts as equal.
    pub per_channel: u8,
    /// Share of pixels (0..1) allowed to differ by more than `per_channel`.
    pub mismatched: f64,
}

impl Default for Tolerance {
    fn default() -> Self {
        Self {
            per_channel: 2,
            mismatched: 0.001,
        }
    }
}

fn reference_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/references")
        .join(format!("{name}.png"))
}

fn updating() -> bool {
    std::env::var("LIMEN_UPDATE_REFERENCES").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Compares `image` with the reference `name`, or rewrites the reference
/// when `LIMEN_UPDATE_REFERENCES` is set. On a mismatch, the actual picture
/// and a difference picture go to `target/scenarios/`.
#[track_caller]
pub fn check_reference(name: &str, image: &RgbaImage, tolerance: Tolerance) {
    // The references are lavapipe's pictures: on lavapipe no pixel may
    // differ by more than the rounding allowance (a share of differing
    // pixels could hide a small wrong area, a cursor cell's worth). A GPU
    // rounds and filters differently and keeps the share.
    let tolerance = if crate::harness::software_gpu() {
        Tolerance {
            mismatched: 0.0,
            ..tolerance
        }
    } else {
        tolerance
    };
    let path = reference_path(name);
    if updating() {
        image.save_png(&path).expect("writing the reference");
        eprintln!("updated reference {}", path.display());
        return;
    }
    let reference = RgbaImage::load_png(&path).unwrap_or_else(|err| {
        panic!(
            "cannot load reference {} ({err:#}); run with LIMEN_UPDATE_REFERENCES=1 to create it",
            path.display()
        )
    });
    assert_eq!(
        (reference.width, reference.height),
        (image.width, image.height),
        "picture size differs from reference {name}"
    );

    let mut diff = RgbaImage {
        width: image.width,
        height: image.height,
        pixels: Vec::with_capacity(image.pixels.len()),
    };
    let mut mismatched = 0usize;
    let mut worst = 0u8;
    for (a, r) in image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(reference.pixels.as_chunks::<4>().0)
    {
        let d = a.iter().zip(r).map(|(a, r)| a.abs_diff(*r)).max().unwrap();
        worst = worst.max(d);
        if d > tolerance.per_channel {
            mismatched += 1;
            diff.pixels.extend_from_slice(&[255, 0, 255, 255]);
        } else {
            let grey = r[0] / 4 + r[1] / 4 + r[2] / 4;
            diff.pixels.extend_from_slice(&[grey, grey, grey, 255]);
        }
    }
    let total = (image.width * image.height) as usize;
    let share = mismatched as f64 / total as f64;
    if share > tolerance.mismatched {
        let dir = artifacts_dir();
        let actual_path = dir.join(format!("{name}.actual.png"));
        let diff_path = dir.join(format!("{name}.diff.png"));
        image
            .save_png(&actual_path)
            .expect("saving the actual picture");
        diff.save_png(&diff_path).expect("saving the difference");
        panic!(
            "picture differs from reference {name}: {mismatched} of {total} pixels \
             ({:.3}%) differ by more than {} (worst {worst}); see {} and {}",
            share * 100.0,
            tolerance.per_channel,
            actual_path.display(),
            diff_path.display()
        );
    }
}
