//! Colour: client pixels, the working image and outputs.
//!
//! - Client buffers (shm, 8 bits per channel) are taken as sRGB-encoded with
//!   premultiplied alpha, which is what Wayland clients produce. The compose
//!   shader un-premultiplies, decodes to linear light and premultiplies again,
//!   so blending is correct for translucent pixels too (a plain sRGB texture
//!   view would decode the premultiplied values, which is wrong where alpha is
//!   between 0 and 1).
//! - The working image holds linear light, premultiplied, in half floats.
//! - The present pass encodes to the output's transfer function (sRGB for
//!   every SDR output for now).

use std::{fmt, str::FromStr};

/// sRGB electro-optical transfer function: encoded value to linear light.
pub fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Inverse of [`srgb_to_linear`].
pub fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// A colour in linear light with premultiplied alpha.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinearRgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl LinearRgba {
    pub fn to_wgpu(self) -> wgpu::Color {
        wgpu::Color {
            r: f64::from(self.r),
            g: f64::from(self.g),
            b: f64::from(self.b),
            a: f64::from(self.a),
        }
    }
}

/// An opaque colour as 8-bit sRGB, the way people write colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Srgb8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Srgb8 {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn to_linear(self) -> LinearRgba {
        let f = |c: u8| srgb_to_linear(f32::from(c) / 255.0);
        LinearRgba {
            r: f(self.r),
            g: f(self.g),
            b: f(self.b),
            a: 1.0,
        }
    }

    pub fn to_array(self) -> [u8; 3] {
        [self.r, self.g, self.b]
    }
}

impl FromStr for Srgb8 {
    type Err = String;

    /// Parses `rrggbb` or `#rrggbb`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex = s.strip_prefix('#').unwrap_or(s);
        if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("{s:?} is not a colour (expected rrggbb)"));
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap();
        Ok(Self::new(byte(0), byte(2), byte(4)))
    }
}

impl fmt::Display for Srgb8 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_functions_round_trip() {
        for i in 0..=255u8 {
            let c = f32::from(i) / 255.0;
            let back = linear_to_srgb(srgb_to_linear(c));
            assert!((back - c).abs() < 1e-5, "{i}: {back} != {c}");
        }
    }

    #[test]
    fn known_values() {
        assert_eq!(srgb_to_linear(0.0), 0.0);
        assert!((srgb_to_linear(1.0) - 1.0).abs() < 1e-6);
        // Mid grey in sRGB is about 21.4% linear light.
        assert!((srgb_to_linear(0.5) - 0.214).abs() < 1e-3);
    }

    #[test]
    fn parses_colours() {
        assert_eq!("#ff8000".parse::<Srgb8>().unwrap(), Srgb8::new(255, 128, 0));
        assert_eq!("0a0b0c".parse::<Srgb8>().unwrap(), Srgb8::new(10, 11, 12));
        assert!("#fff".parse::<Srgb8>().is_err());
        assert!("zzzzzz".parse::<Srgb8>().is_err());
    }
}
