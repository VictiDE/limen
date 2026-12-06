//! Effects the window manager has limen draw on a window of any client
//! (`limen_window_effects_v1`, `docs/window-effects.md`): what was set for
//! the window ([`WindowFx`]) and what each of its drawn surfaces gets of it
//! ([`SurfaceFx`], in that surface's own logical pixels, so that it follows
//! the surface wherever it is drawn: a node's motion, box fitting and
//! scale, a closing window's snapshot).
//!
//! The scene decides which surface gets what:
//!
//! - colour (`set_color`) and dim (`set_dim`): every surface of the window,
//!   its decorations and popups included;
//! - the corner clip: the content's tree (the window's surface and its
//!   subsurfaces), not popups (a menu reaching past the window stays whole)
//!   and not the window manager's decorations;
//! - the blur: one glass region under the content tree's lowest surface;
//! - the shadow: drawn before the window's lowest surface, whatever it is.
//!
//! Hit testing never looks at any of it: input is unchanged.

use std::sync::Arc;

use super::tree::{SceneSurface, clamp_radii};
use crate::render::color::srgb_to_linear;

/// A shadow, in the window's logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadowFx {
    /// sRGB-encoded, straight alpha.
    pub color: [f64; 4],
    /// The blur radius; σ is half of it.
    pub radius: f64,
    pub offset: [f64; 2],
    pub spread: f64,
}

/// Blur behind the window, in the window's logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlurFx {
    pub sigma: f64,
    /// sRGB-encoded rgb and the amount.
    pub tint: [f64; 4],
    pub saturation: f64,
}

/// The window's colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorFx {
    pub saturation: f64,
    pub brightness: f64,
    /// sRGB-encoded rgb and the amount.
    pub tint: [f64; 4],
}

/// Dimming: towards an sRGB colour by an amount.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DimFx {
    pub amount: f64,
    pub color: [f64; 3],
}

/// What the window manager set for a window. The default draws nothing.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WindowFx {
    /// Corner radii: top left, top right, bottom right, bottom left.
    pub radii: [f64; 4],
    /// The shape's growth for the shadow and the blur: left, top, right,
    /// bottom.
    pub outset: [f64; 4],
    pub shadow: Option<ShadowFx>,
    pub blur: Option<BlurFx>,
    pub dim: Option<DimFx>,
    pub color: Option<ColorFx>,
    /// A window shader (`protocol::wm::effects`), by id.
    pub shader: Option<u64>,
}

impl WindowFx {
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }
}

/// A rounded rectangle in a surface's own logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalShape {
    /// x, y, width, height.
    pub rect: [f64; 4],
    /// top left, top right, bottom right, bottom left.
    pub radii: [f64; 4],
}

/// Colour operations of a quad, linear light: saturation, brightness, then
/// a mix towards the tint, then towards the dim colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorOps {
    pub saturation: f32,
    pub brightness: f32,
    /// Linear rgb and the amount.
    pub tint: [f32; 4],
    pub dim: [f32; 4],
}

/// The shadow of a surface: the shape it is cast by (the window's shape in
/// the surface's pixels) and the shadow's values in the same pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalShadow {
    pub shape: LocalShape,
    /// Linear, premultiplied.
    pub color: [f32; 4],
    pub sigma: f64,
    pub offset: [f64; 2],
    pub spread: f64,
}

/// The blur under a surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalBlur {
    pub shape: LocalShape,
    pub sigma: f64,
    pub tint: [f64; 4],
    pub saturation: f64,
}

/// What one drawn surface gets of its window's effects.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SurfaceFx {
    pub color: Option<ColorOps>,
    /// The corner clip.
    pub clip: Option<LocalShape>,
    pub shadow: Option<LocalShadow>,
    pub blur: Option<LocalBlur>,
}

impl SurfaceFx {
    pub fn is_none(&self) -> bool {
        self.color.is_none() && self.clip.is_none() && self.shadow.is_none() && self.blur.is_none()
    }
}

/// The most a shadow's radius and spread, a blur's σ, and corner radii may
/// be, logical pixels.
pub const MAX_SHADOW: f64 = 256.0;
pub const MAX_BLUR: f64 = 64.0;
pub const MAX_RADIUS: f64 = 1024.0;
/// Saturation and brightness: 0 to this.
pub const MAX_FACTOR: f64 = 4.0;

fn linear(rgb: [f64; 3]) -> [f32; 3] {
    rgb.map(|c| srgb_to_linear(c.clamp(0.0, 1.0) as f32))
}

/// The colour operations of a window, or `None` when they change nothing.
pub fn color_ops(fx: &WindowFx) -> Option<ColorOps> {
    let color = fx.color.filter(|c| {
        (c.saturation - 1.0).abs() > 1e-6 || (c.brightness - 1.0).abs() > 1e-6 || c.tint[3] > 0.0
    });
    let dim = fx.dim.filter(|d| d.amount > 0.0);
    if color.is_none() && dim.is_none() {
        return None;
    }
    let (saturation, brightness, tint) = match color {
        Some(c) => {
            let [r, g, b] = linear([c.tint[0], c.tint[1], c.tint[2]]);
            (
                c.saturation.clamp(0.0, MAX_FACTOR) as f32,
                c.brightness.clamp(0.0, MAX_FACTOR) as f32,
                [r, g, b, c.tint[3].clamp(0.0, 1.0) as f32],
            )
        }
        None => (1.0, 1.0, [0.0; 4]),
    };
    let dim = match dim {
        Some(d) => {
            let [r, g, b] = linear(d.color);
            [r, g, b, d.amount.clamp(0.0, 1.0) as f32]
        }
        None => [0.0; 4],
    };
    Some(ColorOps {
        saturation,
        brightness,
        tint,
        dim,
    })
}

/// Where the surfaces of one window are in the scene's list, as
/// `push_window` made them.
#[derive(Debug, Clone, Default)]
pub struct WindowRanges {
    /// Every surface of the window.
    pub all: std::ops::Range<usize>,
    /// Its content's tree (surface and subsurfaces).
    pub content: std::ops::Range<usize>,
}

/// Gives the surfaces of a window what they get of `fx`. `geometry` is
/// where the window geometry (the content's box) is drawn, global logical
/// pixels; `factor` the node's box fitting times scale per axis.
pub fn apply(
    out: &mut [SceneSurface],
    ranges: &WindowRanges,
    fx: &WindowFx,
    geometry: [f64; 4],
    factor: [f64; 2],
) {
    if fx.is_none() || ranges.all.is_empty() {
        return;
    }
    let mean = 0.5 * (factor[0] + factor[1]);
    let [x, y, w, h] = geometry;
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let radii = clamp_radii(w, h, fx.radii.map(|r| (r.clamp(0.0, MAX_RADIUS)) * mean));
    let [ol, ot, or, ob] = fx.outset.map(|o| o.clamp(0.0, MAX_SHADOW));
    let outer = [
        x - ol * factor[0],
        y - ot * factor[1],
        w + (ol + or) * factor[0],
        h + (ot + ob) * factor[1],
    ];
    let grown = (ol.max(ot).max(or).max(ob)) * mean;
    let outer_radii = clamp_radii(
        outer[2],
        outer[3],
        radii.map(|r| if r > 0.0 { r + grown } else { 0.0 }),
    );
    let color = color_ops(fx);
    let clip = fx.radii.iter().any(|r| *r > 0.0);
    let shadow = fx
        .shadow
        .filter(|s| s.color[3] > 0.0 && (s.radius > 0.0 || s.spread > 0.0));
    let blur = fx.blur.filter(|b| b.sigma > 0.0);
    let to_local = |s: &SceneSurface, rect: [f64; 4], radii: [f64; 4]| {
        let sx = if s.dst[2] > 0.0 {
            s.logical_size[0] / s.dst[2]
        } else {
            1.0
        };
        let sy = if s.dst[3] > 0.0 {
            s.logical_size[1] / s.dst[3]
        } else {
            1.0
        };
        let m = 0.5 * (sx + sy);
        (
            LocalShape {
                rect: [
                    (rect[0] - s.dst[0]) * sx,
                    (rect[1] - s.dst[1]) * sy,
                    rect[2] * sx,
                    rect[3] * sy,
                ],
                radii: radii.map(|r| r * m),
            },
            m,
        )
    };
    let first = ranges.all.start;
    let first_content = (!ranges.content.is_empty()).then_some(ranges.content.start);
    for i in ranges.all.clone() {
        let s = &out[i];
        let mut surface = SurfaceFx {
            color,
            ..Default::default()
        };
        if clip && ranges.content.contains(&i) {
            surface.clip = Some(to_local(s, geometry, radii).0);
        }
        if let Some(sh) = shadow.filter(|_| i == first) {
            let (shape, m) = to_local(s, outer, outer_radii);
            let a = sh.color[3].clamp(0.0, 1.0) as f32;
            let [r, g, b] = linear([sh.color[0], sh.color[1], sh.color[2]]);
            surface.shadow = Some(LocalShadow {
                shape,
                color: [r * a, g * a, b * a, a],
                sigma: 0.5 * sh.radius.clamp(0.0, MAX_SHADOW) * mean * m,
                offset: [
                    sh.offset[0].clamp(-MAX_SHADOW, MAX_SHADOW) * factor[0] * m,
                    sh.offset[1].clamp(-MAX_SHADOW, MAX_SHADOW) * factor[1] * m,
                ],
                spread: sh.spread.clamp(0.0, MAX_SHADOW) * mean * m,
            });
        }
        if let Some(bl) = blur.filter(|_| Some(i) == first_content) {
            let (shape, m) = to_local(s, outer, outer_radii);
            surface.blur = Some(LocalBlur {
                shape,
                // In the surface's logical pixels: the material pass scales
                // it to output pixels as any region's.
                sigma: bl.sigma.clamp(0.0, MAX_BLUR) * mean * m,
                tint: bl.tint,
                saturation: bl.saturation.clamp(0.0, MAX_FACTOR),
            });
        }
        if !surface.is_none() {
            out[i].fx = Some(Arc::new(surface));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_colour_changes_nothing() {
        let fx = WindowFx {
            color: Some(ColorFx {
                saturation: 1.0,
                brightness: 1.0,
                tint: [1.0, 0.0, 0.0, 0.0],
            }),
            dim: Some(DimFx {
                amount: 0.0,
                color: [0.0; 3],
            }),
            ..Default::default()
        };
        assert_eq!(color_ops(&fx), None);
        let dim = WindowFx {
            dim: Some(DimFx {
                amount: 0.25,
                color: [1.0, 1.0, 1.0],
            }),
            ..Default::default()
        };
        let ops = color_ops(&dim).unwrap();
        assert_eq!(ops.dim, [1.0, 1.0, 1.0, 0.25]);
        assert_eq!((ops.saturation, ops.brightness), (1.0, 1.0));
    }
}
