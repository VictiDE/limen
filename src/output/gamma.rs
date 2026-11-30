//! Gamma ramps: three lookup tables (red, green, blue) of `size` 16-bit
//! entries each, applied by the display after limen's frame
//! (`wlr-gamma-control-unstable-v1`, `protocol::gamma`; night light).
//!
//! A ramp maps the frame's *encoded* values (what the scan-out image holds:
//! sRGB-encoded, 8 or 10 bits) to what goes to the monitor, as a KMS
//! `GAMMA_LUT` does: the input is spread over the entries (entry `i` is the
//! input `i / (size - 1)`) and values between two entries are interpolated
//! linearly. Nothing in limen's own pipeline uses it: on DRM the display
//! engine applies it after scan-out (`backend::drm::gamma`), so neither
//! screenshots nor screen captures (which read limen's frames) carry it.
//! [`GammaRamp::apply_rgba`] does the same on the CPU for what the headless
//! backend "shows" (`Limen::read_displayed_frame`): tests check pixels
//! through it.

use std::sync::Arc;

use crate::render::capture::RgbaImage;

/// The largest ramp size limen hands out (`gamma_size`). KMS drivers have
/// 256 to 4096 entries; 65536 bounds what a client's table can make limen
/// read (384 KiB).
pub const MAX_SIZE: u32 = 65536;

/// A ramp: `size` red entries, then `size` green, then `size` blue, as the
/// protocol's table has them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GammaRamp(Arc<[u16]>);

impl GammaRamp {
    /// A ramp from the protocol's table; `None` unless it holds three
    /// channels of at least two entries each.
    pub fn new(values: Vec<u16>) -> Option<Self> {
        (values.len().is_multiple_of(3)
            && values.len() >= 6
            && values.len() / 3 <= MAX_SIZE as usize)
            .then(|| Self(values.into()))
    }

    /// The table read from a client's file, native byte order (as the
    /// client wrote its `u16`s).
    pub fn from_ne_bytes(bytes: &[u8]) -> Option<Self> {
        if !bytes.len().is_multiple_of(2) {
            return None;
        }
        Self::new(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_ne_bytes(*b))
                .collect(),
        )
    }

    /// The ramp that changes nothing.
    pub fn identity(size: usize) -> Self {
        let size = size.max(2);
        let channel = (0..size).map(|i| (65535 * i / (size - 1)) as u16);
        Self(
            channel
                .clone()
                .chain(channel.clone())
                .chain(channel)
                .collect(),
        )
    }

    /// Entries per channel.
    pub fn size(&self) -> usize {
        self.0.len() / 3
    }

    /// The red, green and blue tables.
    pub fn channels(&self) -> [&[u16]; 3] {
        let n = self.size();
        [&self.0[..n], &self.0[n..2 * n], &self.0[2 * n..]]
    }

    /// The whole table, as the protocol has it.
    pub fn values(&self) -> &[u16] {
        &self.0
    }

    /// `input` (0..1, an encoded value) through `channel` (0 red, 1 green,
    /// 2 blue), 0..1.
    pub fn map(&self, channel: usize, input: f64) -> f64 {
        let table = self.channels()[channel];
        let x = input.clamp(0.0, 1.0) * (table.len() - 1) as f64;
        let i = (x.floor() as usize).min(table.len() - 2);
        let f = x - i as f64;
        let a = f64::from(table[i]);
        let b = f64::from(table[i + 1]);
        (a + (b - a) * f) / 65535.0
    }

    /// An 8-bit value through `channel`, as an 8-bit display shows it.
    pub fn map_u8(&self, channel: usize, value: u8) -> u8 {
        (self.map(channel, f64::from(value) / 255.0) * 255.0).round() as u8
    }

    /// Applies the ramp to an RGBA image in place (alpha untouched): what
    /// a monitor would get with this ramp in the display engine.
    pub fn apply_rgba(&self, image: &mut RgbaImage) {
        let tables: [[u8; 256]; 3] =
            std::array::from_fn(|c| std::array::from_fn(|v| self.map_u8(c, v as u8)));
        for px in image.pixels.as_chunks_mut::<4>().0 {
            for c in 0..3 {
                px[c] = tables[c][usize::from(px[c])];
            }
        }
    }

    /// Whether every entry is 0: a black screen (accepted from a
    /// privileged client; see `docs/color.md`).
    pub fn is_black(&self) -> bool {
        self.0.iter().all(|&v| v == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A white-point ramp as wlsunset and gammastep make them: every
    /// encoded value scaled by a factor per channel.
    fn warm(size: usize, factors: [f64; 3]) -> GammaRamp {
        let mut values = Vec::new();
        for f in factors {
            for i in 0..size {
                values.push((65535.0 * i as f64 / (size - 1) as f64 * f).round() as u16);
            }
        }
        GammaRamp::new(values).unwrap()
    }

    #[test]
    fn tables_must_hold_three_channels() {
        assert!(GammaRamp::new(vec![0; 5]).is_none());
        assert!(
            GammaRamp::new(vec![0; 3]).is_none(),
            "one entry per channel"
        );
        assert!(GammaRamp::new(vec![0; 6]).is_some());
        assert!(GammaRamp::new(vec![0; 3 * MAX_SIZE as usize + 3]).is_none());
        assert!(GammaRamp::from_ne_bytes(&[0; 13]).is_none());
        let r = GammaRamp::from_ne_bytes(&[1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0]).unwrap();
        if cfg!(target_endian = "little") {
            assert_eq!(r.values(), &[1, 2, 3, 4, 5, 6]);
        }
        assert_eq!(r.size(), 2);
    }

    #[test]
    fn identity_changes_nothing_at_any_size() {
        for size in [2, 256, 257, 1024, 4096] {
            let r = GammaRamp::identity(size);
            assert_eq!(r.size(), size);
            for v in 0..=255u8 {
                for c in 0..3 {
                    assert_eq!(r.map_u8(c, v), v, "size {size}");
                }
            }
        }
    }

    /// 256 entries on 8-bit values: each value is its own entry. 1024 and
    /// 4096 entries (NVIDIA, AMD): 8-bit values fall between entries and
    /// are interpolated; a linear ramp gives the same result.
    #[test]
    fn a_warm_ramp_scales_each_channel() {
        for size in [256, 1024, 4096] {
            let r = warm(size, [1.0, 0.8, 0.6]);
            assert_eq!(r.map_u8(0, 200), 200);
            assert_eq!(r.map_u8(1, 200), 160);
            assert_eq!(r.map_u8(2, 200), 120);
            assert_eq!(r.map_u8(2, 255), 153);
            assert_eq!(r.map_u8(2, 0), 0);
        }
        // Between two entries of a short ramp: interpolated.
        let r = GammaRamp::new(vec![0, 65535, 0, 32768, 65535, 0]).unwrap();
        assert!((r.map(0, 0.25) - 0.25).abs() < 1e-9);
        assert!((r.map(1, 0.5) - 0.25).abs() < 1e-4, "half of a half");
        assert!((r.map(2, 0.25) - 0.75).abs() < 1e-9, "inverted ramp");
    }

    #[test]
    fn applies_to_an_image_but_not_alpha() {
        let mut image = RgbaImage {
            width: 2,
            height: 1,
            pixels: vec![255, 255, 255, 255, 100, 50, 0, 128],
        };
        warm(256, [1.0, 0.5, 0.0]).apply_rgba(&mut image);
        assert_eq!(image.pixels, vec![255, 128, 0, 255, 100, 25, 0, 128]);
        let black = GammaRamp::new(vec![0; 768]).unwrap();
        assert!(black.is_black());
        black.apply_rgba(&mut image);
        assert_eq!(image.pixels, vec![0, 0, 0, 255, 0, 0, 0, 128]);
    }
}
