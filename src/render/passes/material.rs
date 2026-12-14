//! Materials: glass regions drawn under the surfaces that declare them, and
//! the plan that interleaves them with the compose pass.
//!
//! # Where glass is drawn
//!
//! Surfaces are composed back to front. The regions of a surface are drawn
//! right before the surface itself, from a backdrop *capture* (see
//! [`backdrop`](super::backdrop)) of what has been composed so far: every
//! region sees exactly what is drawn before its surface in stacking order,
//! including lower glass.
//!
//! # Glass on glass
//!
//! Captures are made lazily:
//!
//! 1. the first capture is taken right below the lowest surface with glass;
//! 2. a higher surface with glass reuses the latest capture when nothing
//!    drawn since that capture (surfaces and glass alike) overlaps the area
//!    its regions depend on: the regions grown by the refraction depth and
//!    3.5 σ of their blur. The capture's content there is then exactly what
//!    is behind the surface now, so the reuse is free and exact;
//! 3. otherwise a new capture is taken right below that surface. It covers
//!    only the area its regions sample (plus the blur's reach), so glass
//!    on a small popup over a glass window costs a small re-capture;
//! 4. after [`MAX_CAPTURES`] captures in one frame, further surfaces reuse
//!    the latest one. That is the one inexact case: such glass does not see
//!    what was drawn between the last capture and its surface.
//!
//! Regions of one surface share one capture and do not see each other, as
//! the protocol says.
//!
//! # Glass follows its surface
//!
//! The surfaces come from the scene in drawing order (layers below the
//! nodes, the nodes with their decorations and popups, layers above), each
//! with where the compose pass draws it, its node's opacity and clip
//! ([`SurfaceMapping`]). A surface's regions take the same mapping: they
//! move, fit and scale with it, fade with the node (times their own
//! opacity) and are cut by the node's clip; a node that is not drawn has no
//! glass.
//!
//! # Groups
//!
//! The members of a group (`limen_material_group_v1`, version 4) are drawn
//! as one instance, at the place of the first member, with its material.
//! The members' rounded rectangles go to a storage buffer; the shader folds
//! their signed distances with the protocol's smooth minimum
//! (`smin(a, b, k) = min(a, b) − h²k'/4`, `h = max(k' − |a − b|, 0)/k'`,
//! with the fillet kept to corners: `k' = k · clamp(1 − ĝa · ĝb, 0, 1)` of
//! the two unit gradients, so two flush sides do not bulge) and
//! takes the gradient of the fold as the edge's direction, so the bevel,
//! the refraction and the rim light follow the united outline. A side of a
//! member that lies on another member's opposite side, within it, is joined
//! on the CPU ([`group_members`]): the member is extended on into the other
//! with square corners there, so the shared side is not an edge in the
//! field and draws no seam. The instance covers the members'
//! bounding box (a concave fillet lies inside it; where two sides meet at a
//! shallow angle, a fillet's bulge reaches at most k/4 beyond it). Cost per
//! pixel of the box: two rounded-rectangle
//! distances (the outline and the bevel's) and two smooth minima per member,
//! next to one distance of each for a plain region; the backdrop reads are
//! the same.
//!
//! # A client's shader
//!
//! A region given a material shader (`limen_materials_v1` version 5,
//! [`CustomDraw`]) is one instance like any other, drawn with that
//! shader's pipeline: the same vertex stage and outline as the glass, the
//! same capture at its place in the frame, and a second bind group with
//! its values (box, time, pointer, parameters: [`CustomUniform`]). Each is
//! a render pass of its own, timed with the GPU's timestamps where it has
//! them ([`Watch`]): frames whose draws of a shader take longer than the
//! budget switch it off. Its capture reads the box grown by
//! [`CUSTOM_REACH`] and the blur ladder up to its `set_blur`.
//!
//! # High contrast
//!
//! Every region is an opaque fill of the one high-contrast colour
//! ([`HIGH_CONTRAST_FILL`], which the `contrast` event tells clients), no
//! capture is taken and the backdrop is never sampled.

use std::ops::Range;

use bytemuck::{Pod, Zeroable};
use smithay::wayland::compositor::SurfaceData;

use super::{
    backdrop::{
        Capture, MAX_SIGMA, Pyramid, capture_margin, highest_step, ladder_steps_between, needs_fine,
    },
    compose::{Quad, QuadClip, Scissors},
};
use crate::{
    protocol::materials::{
        HIGH_CONTRAST_FILL, MAX_BLUR, MAX_FILLET, MAX_GROUP_MEMBERS, MAX_SATURATION,
        MaterialRegion, SurfaceBackgroundEffect, SurfaceMaterials,
    },
    render::{
        Renderer, WORKING_FORMAT,
        color::{LinearRgba, srgb_to_linear},
        damage::{Changes, Rect, Region, SurfaceKey},
        effects::EffectEncode,
        profile::FrameStats,
    },
};

/// The most backdrop captures in one frame; see the module documentation.
pub const MAX_CAPTURES: usize = 4;
/// Blur of `ext-background-effect` regions, in logical pixels (σ).
pub const BACKGROUND_EFFECT_BLUR: f32 = 14.0;
/// Extra blur at frost 1, in logical pixels (σ).
const FROST_BLUR: f32 = 14.0;
/// Share of the light that frost 1 scatters into the wide halo.
const FROST_HALO_MIX: f32 = 0.45;
/// The halo is at least this wide, in logical pixels (σ).
const FROST_HALO_MIN: f32 = 28.0;
/// Index of refraction of the glass (the shader uses the same).
const IOR: f32 = 1.5;
/// The steepest the displacement may grow across the band, in pixels of
/// displacement per pixel: below 1 the edge magnifies what is behind it
/// without folding it over.
const MAX_BEVEL_SLOPE: f32 = 0.8;

/// tan of the deviation of a vertical ray entering a surface tilted by θ,
/// for s = sin θ (as in the shader).
fn deviation(s: f32) -> f32 {
    (s.asin() - (s / IOR).asin()).tan()
}

/// The slope of the normalized displacement profile at the edge, for a
/// bevel whose steepest tilt has sine `tilt`: 1 for a flat bevel (the
/// profile is then linear), growing without bound as the bevel gets
/// vertical at the edge.
fn edge_slope(tilt: f32) -> f32 {
    let t = deviation(tilt);
    let d =
        1.0 / (1.0 - tilt * tilt).sqrt() - 1.0 / (IOR * (1.0 - tilt * tilt / (IOR * IOR)).sqrt());
    (1.0 + t * t) * tilt * d / t
}

/// The sine of the steepest tilt of the bevel for a refraction of `depth`
/// over `band` pixels: as steep as possible (a rounder, more glass-like
/// edge) while the displacement grows by at most [`MAX_BEVEL_SLOPE`] per
/// pixel. When even a flat bevel is too steep (depth close to the band),
/// the bevel is flat and the shader widens the blur where it folds.
pub fn bevel_tilt(depth: f32, band: f32) -> f32 {
    const FLAT: f32 = 0.05;
    const STEEP: f32 = 0.995;
    if depth <= 0.0 || band <= 0.0 {
        return 0.0;
    }
    let allowed = MAX_BEVEL_SLOPE * band / depth;
    if allowed <= edge_slope(FLAT) {
        return FLAT;
    }
    if allowed >= edge_slope(STEEP) {
        return STEEP;
    }
    let (mut lo, mut hi) = (FLAT, STEEP);
    for _ in 0..40 {
        let mid = 0.5 * (lo + hi);
        if edge_slope(mid) > allowed {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    lo
}

/// The high-contrast fill of every region, in linear light.
fn high_contrast_fill() -> [f32; 3] {
    HIGH_CONTRAST_FILL.map(|c| srgb_to_linear(f32::from(c) / 255.0))
}

/// The backdrop's tone that leaves it as it is (`limen_materials_v1`
/// version 3): saturation 1, vibrance 0, luminance floor 0 and ceiling 1.
/// The shader skips each part whose values are these exactly.
pub const NEUTRAL_TONE: [f32; 4] = [1.0, 0.0, 0.0, 1.0];

/// A region's tone as the shader takes it: saturation (clamped to
/// [`MAX_SATURATION`]), vibrance, and the luminance floor and ceiling, grey
/// levels sRGB-encoded as the protocol gives them (the curve works on that
/// lightness), the floor at most the ceiling. Black and white stay exactly
/// 0 and 1, so a default range is skipped.
fn tone(saturation: (f64, f64), range: (f64, f64)) -> [f32; 4] {
    let ceiling = range.1.clamp(0.0, 1.0) as f32;
    let floor = (range.0.clamp(0.0, 1.0) as f32).min(ceiling);
    [
        saturation.0.clamp(0.0, MAX_SATURATION) as f32,
        saturation.1.clamp(0.0, 1.0) as f32,
        floor,
        ceiling,
    ]
}

/// One region ready to draw, in output pixels. Compared between frames by
/// the damage tracker.
#[derive(Debug, Clone, PartialEq)]
pub struct GlassRegion {
    /// x, y, width, height.
    pub rect: [f32; 4],
    /// The area drawn: the shape plus one pixel for the antialiased edge,
    /// clipped to the surface and to the node's clip. x0, y0, x1, y1.
    pub bounds: [f32; 4],
    /// Clamped corner radii: top left, top right, bottom right, bottom left.
    pub radii: [f32; 4],
    /// Radii of the bevel's distance field: at least the band width.
    pub bevel_radii: [f32; 4],
    /// Blur σ.
    pub sigma: f32,
    /// Frost, 0..1.
    pub frost: f32,
    /// Refraction: largest displacement and band width.
    pub depth: f32,
    pub band: f32,
    /// Linear rgb and mix factor.
    pub tint: [f32; 4],
    /// Rim light intensity and width.
    pub rim: [f32; 2],
    /// The backdrop's tone: saturation, vibrance, luminance floor and
    /// ceiling sRGB-encoded ([`NEUTRAL_TONE`]: as it is).
    pub tone: [f32; 4],
    /// The node's opacity times the region's: multiplies the coverage.
    pub opacity: f32,
    /// The node's rounded clip in output pixels, if it clips the surface;
    /// `bounds` are already cut to its rectangle.
    pub clip: Option<QuadClip>,
    /// Output pixels per logical pixel.
    pub scale: f32,
    /// Draw an opaque fill of this linear colour instead of glass.
    pub fill: Option<[f32; 3]>,
    /// A group's members, in drawing order (empty for a plain region; then
    /// `rect` and the radii are the shape). For a group, `rect` is the
    /// members' bounding box.
    pub members: Vec<GroupMember>,
    /// Drawn by a client's shader instead of the glass (version 5); the
    /// fields above stay what the built-in glass would draw.
    pub custom: Option<CustomDraw>,
    /// In the shape of a client's mask (version 7) stretched over `rect`,
    /// instead of the rounded rectangle.
    pub mask: Option<MaskDraw>,
}

/// A region in the shape of a mask, in one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaskDraw {
    /// The mask (`protocol::materials`' id).
    pub id: u64,
    /// Its texels, wide and high.
    pub size: [f32; 2],
    /// Its height's blur in texels; 0 for a mask without a height.
    pub softness: f32,
}

/// What building glass needs to know of a mask.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaskInfo {
    pub width: u32,
    pub height: u32,
    /// The shape's depth in texels (`render::mask::Field::depth`).
    pub depth: f32,
    /// Its height's blur in texels (`render::mask::Field::softness`).
    pub softness: f32,
}

/// A mask's texture and the bind group that reads it; with its field, to
/// make it again on a new device.
#[derive(Debug)]
struct MaskTexture {
    field: std::sync::Arc<crate::render::mask::Field>,
    bind_group: wgpu::BindGroup,
    _texture: wgpu::Texture,
}

/// How far a material shader may read what is behind it beyond its box,
/// logical pixels; further reads are clamped to that edge.
pub const CUSTOM_REACH: f32 = 32.0;

/// A region drawn by a client's material shader, in one frame. Compared
/// between frames with the rest of the region: its time and pointer are
/// here only when the shader reads them, so only then do they repaint it.
#[derive(Debug, Clone, PartialEq)]
pub struct CustomDraw {
    /// The shader (`protocol::materials`' id).
    pub program: u64,
    /// The region's parameters, linear and premultiplied for colours.
    pub params: [[f32; 4]; crate::protocol::materials::PARAMETERS],
    /// Seconds since the shader was made; 0 unless it is animated, and 0
    /// with reduced motion; for a paced one (version 6), rounded down to a
    /// step.
    pub time: f32,
    /// The pointer, logical pixels from the box's corner, when the shader
    /// reads it and the pointer is on this output.
    pub pointer: Option<[f32; 2]>,
    /// `MaterialIn::flags`.
    pub flags: u32,
    /// It keeps frames coming while it is drawn.
    pub animated: bool,
    /// It reads the pointer.
    pub reads_pointer: bool,
}

/// What a material shader needs known to be drawn in a frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProgramInfo {
    /// It supplies its own outline (`material_outline`).
    pub outline: bool,
    pub animated: bool,
    pub pointer: bool,
    /// Paced (version 6): the steps its time moves in a second.
    pub fps: Option<f32>,
    /// When it was made, on the backend's clock.
    pub created: std::time::Duration,
}

impl ProgramInfo {
    /// Its time at `now`: seconds since it was made, for a paced one
    /// rounded down to a multiple of 1/N s.
    pub fn time_at(&self, now: std::time::Duration) -> f32 {
        let t = now.saturating_sub(self.created).as_secs_f64();
        match self.fps {
            Some(n) => ((t * f64::from(n)).floor() / f64::from(n)) as f32,
            None => t as f32,
        }
    }

    /// When a paced one's time next moves, after `now`.
    pub fn next_step(&self, now: std::time::Duration) -> Option<std::time::Duration> {
        let n = f64::from(self.fps?);
        let t = now.saturating_sub(self.created).as_secs_f64();
        let next = ((t * n).floor() + 1.0) / n;
        Some(self.created + std::time::Duration::from_secs_f64(next))
    }
}

/// What building a frame's glass needs beyond the surfaces: the
/// compositor's switches and what material shaders read.
#[derive(Debug, Clone, Copy)]
pub struct GlassContext<'a> {
    pub high_contrast: bool,
    /// The usable material shaders, by id.
    pub programs: &'a std::collections::HashMap<u64, ProgramInfo>,
    /// Shaders with their own outline that are not used (version 6: their
    /// regions draw nothing), by id.
    pub dark: &'a std::collections::HashSet<u64>,
    /// The frame's time on the backend's clock.
    pub now: std::time::Duration,
    /// The pointer in this frame's pixels, when it is on its output.
    pub pointer: Option<[f32; 2]>,
    pub reduced_motion: bool,
    /// The usable masks (version 7), by id: a region whose mask is not
    /// among them draws nothing.
    pub masks: &'a std::collections::HashMap<u64, MaskInfo>,
}

/// No programs: for frames that draw no client shader.
static NO_PROGRAMS: std::sync::LazyLock<std::collections::HashMap<u64, ProgramInfo>> =
    std::sync::LazyLock::new(std::collections::HashMap::new);
static NO_DARK: std::sync::LazyLock<std::collections::HashSet<u64>> =
    std::sync::LazyLock::new(std::collections::HashSet::new);
static NO_MASKS: std::sync::LazyLock<std::collections::HashMap<u64, MaskInfo>> =
    std::sync::LazyLock::new(std::collections::HashMap::new);

impl GlassContext<'static> {
    /// Glass as the protocol's built-in material only.
    pub fn plain(high_contrast: bool) -> Self {
        Self {
            high_contrast,
            programs: &NO_PROGRAMS,
            dark: &NO_DARK,
            now: std::time::Duration::ZERO,
            pointer: None,
            reduced_motion: false,
            masks: &NO_MASKS,
        }
    }
}

/// One member of a group, in output pixels, as the shader folds it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroupMember {
    /// x, y, width, height, extended across joined sides.
    pub rect: [f32; 4],
    /// Clamped radii; 0 at the corners of joined sides.
    pub radii: [f32; 4],
    /// Radii of the bevel's field.
    pub bevel_radii: [f32; 4],
    /// Width of the smooth union with the members before it (0: a plain
    /// union; not used for the first member).
    pub fillet: f32,
}

impl GlassRegion {
    fn frost_sigma(&self) -> f32 {
        self.frost * FROST_BLUR * self.scale
    }

    fn total_sigma(&self) -> f32 {
        (self.sigma.powi(2) + self.frost_sigma().powi(2)).sqrt()
    }

    fn halo(&self) -> (f32, f32) {
        if self.frost <= 0.0 {
            return (0.0, 0.0);
        }
        let sigma = (3.0 * self.total_sigma()).max(FROST_HALO_MIN * self.scale);
        (sigma.min(MAX_SIGMA), self.frost * FROST_HALO_MIX)
    }

    /// The most the shader widens the blur at the refracting edge, where
    /// the backdrop would be squeezed: half the excess of the sample's speed
    /// over the pixel's. Zero unless the depth is too large for the band
    /// (see [`bevel_tilt`]); at most the depth.
    fn edge_widening(&self) -> f32 {
        if self.depth <= 0.0 || self.band <= 0.0 {
            return 0.0;
        }
        let slope = self.depth * edge_slope(bevel_tilt(self.depth, self.band)) / self.band;
        let stretch = (slope - 1.0).max(1.0);
        (0.5 * (stretch * stretch - 1.0).sqrt()).min(self.depth)
    }

    /// The largest σ the shader may ask for: the blur with frost, the
    /// widening at the refracting edge, and the frost halo.
    fn sigma_needed(&self) -> f32 {
        if self.custom.is_some() {
            return self.sigma.min(MAX_SIGMA);
        }
        let blur = (self.total_sigma().powi(2) + self.edge_widening().powi(2)).sqrt();
        blur.max(self.halo().0).min(MAX_SIGMA)
    }

    /// The ladder steps the shader may read for this region (bit k for
    /// step k): around every σ from the plain blur to the blur widened at a
    /// refracting edge, and around the frost halo.
    fn steps(&self) -> u32 {
        if self.custom.is_some() {
            // Every step up to its blur: the shader asks for any σ below.
            return ladder_steps_between(0.0, self.sigma.min(MAX_SIGMA));
        }
        let low = self.total_sigma().min(MAX_SIGMA);
        let high = (self.total_sigma().powi(2) + self.edge_widening().powi(2))
            .sqrt()
            .min(MAX_SIGMA);
        let mut steps = ladder_steps_between(low, high);
        let (halo, _) = self.halo();
        if halo > 0.0 {
            steps |= ladder_steps_between(halo, halo);
        }
        steps
    }

    fn top_step(&self) -> u32 {
        highest_step(self.steps())
    }

    /// Where the region reads the backdrop: its bounds grown by the
    /// refraction depth.
    fn sample_area(&self) -> [f32; 4] {
        if self.custom.is_some() {
            return grow(self.bounds, CUSTOM_REACH * self.scale + 1.0);
        }
        grow(self.bounds, self.depth + 1.0)
    }

    /// Where a material shader's reads are clamped to: its sample area,
    /// inside the image. x0, y0, x1, y1.
    fn reach(&self, size: (u32, u32)) -> [f32; 4] {
        let a = self.sample_area();
        [
            a[0].max(0.0),
            a[1].max(0.0),
            a[2].min(size.0 as f32),
            a[3].min(size.1 as f32),
        ]
    }

    /// What the region's pixels depend on: the sample area grown by the
    /// reach of the blur. x0, y0, x1, y1 in the working image's pixels
    /// (screen colour blanks glass that read a secret window with it).
    pub(crate) fn dependency_area(&self) -> [f32; 4] {
        grow(self.sample_area(), 3.5 * self.sigma_needed() + 2.0)
    }
}

/// Clamps corner radii (top left, top right, bottom right, bottom left) so
/// that adjacent ones fit their side, by scaling all of them by the same
/// factor (as CSS does).
pub fn clamp_radii(radii: [f32; 4], width: f32, height: f32) -> [f32; 4] {
    let [tl, tr, br, bl] = radii.map(|r| r.max(0.0));
    let mut factor: f32 = 1.0;
    for (sum, side) in [
        (tl + tr, width),
        (bl + br, width),
        (tl + bl, height),
        (tr + br, height),
    ] {
        if sum > side && sum > 0.0 {
            factor = factor.min(side / sum);
        }
    }
    [tl, tr, br, bl].map(|r| r * factor)
}

fn grow(r: [f32; 4], by: f32) -> [f32; 4] {
    [r[0] - by, r[1] - by, r[2] + by, r[3] + by]
}

fn intersect(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    let r = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (r[0] < r[2] && r[1] < r[3]).then_some(r)
}

fn union(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn srgb_colour(rgb: [f64; 3]) -> [f32; 3] {
    rgb.map(|c| srgb_to_linear(c.clamp(0.0, 1.0) as f32))
}

/// Where a surface is drawn, as the compose pass draws it: the material
/// regions of the surface follow the same mapping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfaceMapping {
    /// The rectangle the surface covers on the output (x, y, width,
    /// height), with the node's position, box fitting and scale applied.
    pub dst: [f32; 4],
    /// The surface's own size in logical pixels.
    pub logical: [f64; 2],
    /// The node's opacity.
    pub opacity: f32,
    /// The node's rounded clip, in output pixels, if it clips this surface.
    pub clip: Option<QuadClip>,
    /// The part of the surface that is drawn (a confined node,
    /// `limen_node_v1.set_output`), in output pixels: x, y, width, height.
    /// Glass is cut to it like the surface.
    pub bounds: Option<[f32; 4]>,
}

/// The glass of one surface, from its committed material state: first the
/// `ext-background-effect` blur, then the `limen_materials_v1` regions,
/// bottom to top.
///
/// Regions are in surface-local logical pixels and follow the surface's
/// mapping onto the output: they move, are fitted and scale with it (blur,
/// radii, refraction and rim scale too), fade with the node's opacity and
/// are cut by the node's clip, exactly like the surface itself.
pub fn surface_glass(
    states: &SurfaceData,
    mapping: SurfaceMapping,
    context: &GlassContext<'_>,
) -> Vec<GlassRegion> {
    let high_contrast = context.high_contrast;
    let regions: Vec<MaterialRegion> = if states.cached_state.has::<SurfaceMaterials>() {
        states
            .cached_state
            .get::<SurfaceMaterials>()
            .current()
            .regions
            .clone()
    } else {
        Vec::new()
    };
    let effect = if states.cached_state.has::<SurfaceBackgroundEffect>() && !high_contrast {
        states
            .cached_state
            .get::<SurfaceBackgroundEffect>()
            .current()
            .blur
            .clone()
    } else {
        Vec::new()
    };
    glass_of(&regions, &effect, mapping, context)
}

/// [`surface_glass`] from a surface's regions and background-effect blur
/// rectangles kept elsewhere (a window's snapshot, `render::effects`).
pub fn glass_of(
    regions: &[MaterialRegion],
    effect: &[smithay::utils::Rectangle<i32, smithay::utils::Logical>],
    mapping: SurfaceMapping,
    context: &GlassContext<'_>,
) -> Vec<GlassRegion> {
    let high_contrast = context.high_contrast;
    let effect = if high_contrast { &[][..] } else { effect };
    let [dx, dy, dw, dh] = mapping.dst;
    let [lw, lh] = mapping.logical;
    if (regions.is_empty() && effect.is_empty())
        || lw <= 0.0
        || lh <= 0.0
        || dw <= 0.0
        || dh <= 0.0
        || mapping.opacity <= 0.0
    {
        return Vec::new();
    }

    let sx = dw / lw as f32;
    let sy = dh / lh as f32;
    let scale = 0.5 * (sx + sy);
    let (ox, oy) = (dx, dy);
    let mut clip = [ox, oy, ox + dw, oy + dh];
    if let Some([bx, by, bw, bh]) = mapping.bounds {
        match intersect(clip, [bx, by, bx + bw, by + bh]) {
            Some(r) => clip = r,
            None => return Vec::new(),
        }
    }
    if let Some(c) = mapping.clip {
        let [cx, cy, cw, ch] = c.rect;
        match intersect(clip, [cx, cy, cx + cw, cy + ch]) {
            Some(r) => clip = r,
            None => return Vec::new(),
        }
    }
    let opacity = mapping.opacity.min(1.0);
    let node_clip = mapping.clip;
    let mut out = Vec::new();
    let mut push = |rect: [f32; 4], make: &dyn Fn([f32; 4], [f32; 4]) -> GlassRegion| {
        let shape = [rect[0], rect[1], rect[0] + rect[2], rect[1] + rect[3]];
        if let Some(bounds) = intersect(grow(shape, 1.0), clip) {
            out.push(make(rect, bounds));
        }
    };

    for r in effect {
        let rect = [
            ox + r.loc.x as f32 * sx,
            oy + r.loc.y as f32 * sy,
            r.size.w as f32 * sx,
            r.size.h as f32 * sy,
        ];
        push(rect, &|rect, bounds| GlassRegion {
            rect,
            bounds,
            radii: [0.0; 4],
            bevel_radii: [0.0; 4],
            sigma: (BACKGROUND_EFFECT_BLUR * scale).min(MAX_SIGMA),
            frost: 0.0,
            depth: 0.0,
            band: 0.0,
            tint: [0.0; 4],
            rim: [0.0; 2],
            tone: NEUTRAL_TONE,
            opacity,
            clip: node_clip,
            scale,
            fill: None,
            members: Vec::new(),
            custom: None,
            mask: None,
        });
    }

    // The members drawn as each group, in drawing order: those with a
    // shape, at most `MAX_GROUP_MEMBERS`; a later one is drawn on its own.
    let mut groups: Vec<(u64, Vec<usize>)> = Vec::new();
    let mut member_of: Vec<Option<usize>> = vec![None; regions.len()];
    for (i, region) in regions.iter().enumerate() {
        let (Some(id), Some(shape)) = (region.group, region.shape) else {
            continue;
        };
        // A region with a mask is drawn on its own (version 7).
        if region.mask.is_some() {
            continue;
        }
        if !(shape.width > 0.0 && shape.height > 0.0) {
            continue;
        }
        let g = match groups.iter().position(|(gid, _)| *gid == id) {
            Some(g) => g,
            None => {
                groups.push((id, Vec::new()));
                groups.len() - 1
            }
        };
        if groups[g].1.len() < MAX_GROUP_MEMBERS {
            groups[g].1.push(i);
            member_of[i] = Some(g);
        }
    }
    let to_output = |shape: &crate::protocol::materials::RoundedRect| {
        let rect = [
            ox + shape.x as f32 * sx,
            oy + shape.y as f32 * sy,
            shape.width as f32 * sx,
            shape.height as f32 * sy,
        ];
        let radii = clamp_radii(shape.radii.map(|r| r as f32 * scale), rect[2], rect[3]);
        (rect, radii)
    };

    for (i, region) in regions.iter().enumerate() {
        let Some(shape) = region.shape else {
            continue;
        };
        // Version 6: a shader with its own outline that is not used draws
        // nothing (its box is not its shape); not in high contrast, where
        // every region is the fill.
        if region.version >= limen_protocols::materials::PACED_SINCE
            && !high_contrast
            && region.shader.is_some_and(|id| context.dark.contains(&id))
        {
            continue;
        }
        let region_opacity = opacity * region.opacity.clamp(0.0, 1.0) as f32;
        if !(shape.width > 0.0 && shape.height > 0.0) || region_opacity <= 0.0 {
            continue;
        }
        // Version 7: in the shape of its mask, drawn with the built-in
        // material; nothing while the mask is not usable (failed,
        // destroyed), as its rectangle is not the shape meant.
        let mask = match region.mask {
            Some(id) => match context.masks.get(&id) {
                Some(info) => Some((id, *info)),
                None => continue,
            },
            None => None,
        };
        // A group is drawn at its first member, with that one's material;
        // the other members only lend it their shapes.
        let group = member_of[i].map(|g| &groups[g].1);
        if group.is_some_and(|m| m[0] != i) {
            continue;
        }
        let shapes: Vec<_> = match group {
            Some(m) => m
                .iter()
                .map(|&j| {
                    let s = regions[j].shape.expect("members have shapes");
                    let fillet = if j == i { 0.0 } else { regions[j].fillet };
                    let fillet = if fillet < 0.5 {
                        0.0
                    } else {
                        fillet.min(MAX_FILLET) as f32 * scale
                    };
                    (to_output(&s), fillet)
                })
                .collect(),
            None => vec![(to_output(&shape), 0.0)],
        };
        let ((rect, radii), _) = shapes[0];
        // Depth and band are each at most half the smaller side (of a
        // group's largest member); a mask's, its shape's depth, in output
        // pixels as it is stretched.
        let half = match mask {
            Some((_, info)) => {
                let across = 0.5
                    * (rect[2] / info.width.max(1) as f32 + rect[3] / info.height.max(1) as f32);
                info.depth * across
            }
            None => {
                0.5 * shapes
                    .iter()
                    .map(|((r, _), _)| r[2].min(r[3]))
                    .fold(0.0, f32::max)
            }
        };
        let (mut depth, mut band) = (
            (region.refraction.0 as f32 * scale).min(half),
            (region.refraction.1 as f32 * scale).min(half),
        );
        if depth <= 0.0 || band <= 0.0 {
            (depth, band) = (0.0, 0.0);
        }
        let bevel_radii = clamp_radii(radii.map(|r| r.max(band)), rect[2], rect[3]);
        let (rect, radii, bevel_radii, members, reach) = if mask.is_some() {
            (rect, [0.0; 4], [0.0; 4], Vec::new(), 0.0)
        } else if group.is_some() {
            let members = group_members(&shapes, band, scale);
            let bbox = shapes
                .iter()
                .fold(None, |b: Option<[f32; 4]>, ((r, _), _)| {
                    let e = [r[0], r[1], r[0] + r[2], r[1] + r[3]];
                    Some(b.map_or(e, |b| union(b, e)))
                });
            let [x0, y0, x1, y1] = bbox.expect("a group has a member");
            // Two sides meeting at a shallow angle bulge by less than a
            // quarter of the fillet.
            let bulge = 0.25 * members.iter().map(|m| m.fillet).fold(0.0, f32::max);
            (
                [x0, y0, x1 - x0, y1 - y0],
                [0.0; 4],
                [0.0; 4],
                members,
                bulge,
            )
        } else {
            (rect, radii, bevel_radii, Vec::new(), 0.0)
        };
        let tint = region.tint;
        let rgb = srgb_colour([tint.rgba[0], tint.rgba[1], tint.rgba[2]]);
        let factor = (tint.rgba[3] * tint.amount).clamp(0.0, 1.0) as f32;
        let fill = high_contrast.then(high_contrast_fill);
        // A client's shader, when it is usable (version 5); in high
        // contrast every region is the fill.
        let custom = region
            .shader
            .filter(|_| !high_contrast && mask.is_none())
            .and_then(|id| context.programs.get(&id).map(|p| (id, p)))
            .map(|(id, p)| {
                let time = if p.animated && !context.reduced_motion {
                    p.time_at(context.now)
                } else {
                    0.0
                };
                let pointer = context
                    .pointer
                    .filter(|_| p.pointer)
                    .map(|[x, y]| [(x - rect[0]) / scale, (y - rect[1]) / scale]);
                CustomDraw {
                    program: id,
                    params: region.params,
                    time,
                    pointer,
                    flags: if context.reduced_motion {
                        limen_protocols::materials::shader::REDUCED_MOTION
                    } else {
                        0
                    },
                    animated: p.animated,
                    reads_pointer: p.pointer,
                }
            });
        let reached = [
            rect[0] - reach,
            rect[1] - reach,
            rect[2] + 2.0 * reach,
            rect[3] + 2.0 * reach,
        ];
        push(reached, &|_, bounds| GlassRegion {
            rect,
            bounds,
            radii,
            bevel_radii,
            sigma: (region.blur.min(MAX_BLUR) as f32 * scale).min(MAX_SIGMA),
            frost: region.frost.clamp(0.0, 1.0) as f32,
            depth,
            band,
            tint: [rgb[0], rgb[1], rgb[2], factor],
            rim: [
                region.rim_light.0.clamp(0.0, 1.0) as f32,
                region.rim_light.1 as f32 * scale,
            ],
            tone: tone(region.saturation, region.luminance_range),
            opacity: region_opacity,
            clip: node_clip,
            scale,
            fill,
            members: members.clone(),
            custom: custom.clone(),
            mask: mask.map(|(id, info)| MaskDraw {
                id,
                size: [info.width as f32, info.height as f32],
                softness: info.softness,
            }),
        });
    }
    out
}

/// A group member as drawn: its box (x, y, width, height) and radii, and its
/// fillet, in output pixels.
pub type MemberShape = (([f32; 4], [f32; 4]), f32);

/// The members of a group as the shader folds them: each one's rounded
/// rectangle (output pixels, radii clamped) and fillet, in drawing order.
///
/// Joined sides: where a member's side lies on the opposite side of another
/// member (within 1/256 of a logical pixel) and does not reach past that
/// side's ends, the member is extended into the other and its two corners
/// on that side become square. The union is the same (but for the notches
/// rounded corners left there), and the shared side is no longer an edge of
/// either distance field, so the glass has no seam there.
///
/// How far: through the other but for a margin, so that the two fields do
/// not run flush at the other's far side and the extended corners stay
/// inside the other's rounded ones.
/// The margin is the pair's fillet or the radius of a far corner the member
/// reaches, whichever is larger; at least half the other's depth is taken
/// when that fits inside it. Between the extended side and the shared one
/// the field is then about half the remaining depth deep, beyond any band
/// of a piece thicker than twice its band.
pub fn group_members(shapes: &[MemberShape], band: f32, scale: f32) -> Vec<GroupMember> {
    let eps = (scale / 256.0).max(1e-3);
    let near = |a: f32, b: f32| (a - b).abs() <= eps;
    // Whether [a0, a1] lies within [b0, b1].
    let within = |a0: f32, a1: f32, b0: f32, b1: f32| a0 >= b0 - eps && a1 <= b1 + eps;
    // How far into another member of `depth` to reach, with `fillet` the
    // pair's and `corner` the radius of a far corner the reach would meet.
    let reach = |depth: f32, fillet: f32, corner: f32| {
        let margin = fillet.max(corner);
        (depth - margin)
            .max(0.5 * depth)
            .min(depth - corner)
            .max(0.0)
    };
    // The radius of the far corners [a, b] of `radii` that the span [s0, s1]
    // comes within reach of, on a side running from `o0` to `o1`.
    let far = |radii: [f32; 4], a: usize, b: usize, s0: f32, s1: f32, o0: f32, o1: f32| {
        let mut r: f32 = 0.0;
        if s0 < o0 + radii[a] + eps {
            r = r.max(radii[a]);
        }
        if s1 > o1 - radii[b] - eps {
            r = r.max(radii[b]);
        }
        r
    };
    shapes
        .iter()
        .enumerate()
        .map(|(i, &((r, radii), fillet))| {
            let [x, y, w, h] = r;
            let (mut x0, mut y0, mut x1, mut y1) = (x, y, x + w, y + h);
            // Top left, top right, bottom right, bottom left.
            // The corners at the end of an extension, with how far it went
            // (the least, for a corner two extensions share).
            let mut ends: [Option<f32>; 4] = [None; 4];
            let mut end =
                |c: usize, by: f32| ends[c] = Some(ends[c].map_or(by, |e: f32| e.min(by)));
            // How much an ended corner whose side runs on flush along the
            // other's may be rounded: no more than the extension reaches
            // beyond the other's corner at the joined side.
            let mut cap: [Option<f32>; 4] = [None; 4];
            let mut flush = |c: usize, is: bool, by: f32, near_corner: f32| {
                if is {
                    let most = (by - near_corner).max(0.0);
                    cap[c] = Some(cap[c].map_or(most, |m: f32| m.min(most)));
                }
            };
            for (j, &((o, or), ofillet)) in shapes.iter().enumerate() {
                if i == j {
                    continue;
                }
                // The fillet the fold melts the later of the two with.
                let pair = if j > i { ofillet } else { fillet };
                let [ox, oy, ow, oh] = o;
                let across_x = within(y, y + h, oy, oy + oh);
                let across_y = within(x, x + w, ox, ox + ow);
                if across_x && near(x + w, ox) {
                    // Into the other to the right: its far corners are its
                    // top right and bottom right.
                    let by = reach(ow, pair, far(or, 1, 2, y, y + h, oy, oy + oh));
                    x1 = x1.max(x + w + by);
                    end(1, by);
                    end(2, by);
                    flush(1, near(y, oy), by, or[0]);
                    flush(2, near(y + h, oy + oh), by, or[3]);
                }
                if across_x && near(x, ox + ow) {
                    let by = reach(ow, pair, far(or, 0, 3, y, y + h, oy, oy + oh));
                    x0 = x0.min(x - by);
                    end(0, by);
                    end(3, by);
                    flush(0, near(y, oy), by, or[1]);
                    flush(3, near(y + h, oy + oh), by, or[2]);
                }
                if across_y && near(y + h, oy) {
                    let by = reach(oh, pair, far(or, 3, 2, x, x + w, ox, ox + ow));
                    y1 = y1.max(y + h + by);
                    end(2, by);
                    end(3, by);
                    flush(3, near(x, ox), by, or[0]);
                    flush(2, near(x + w, ox + ow), by, or[1]);
                }
                if across_y && near(y, oy + oh) {
                    let by = reach(oh, pair, far(or, 0, 1, x, x + w, ox, ox + ow));
                    y0 = y0.min(y - by);
                    end(0, by);
                    end(1, by);
                    flush(0, near(x, ox), by, or[3]);
                    flush(1, near(x + w, ox + ow), by, or[2]);
                }
            }
            let rect = [x0, y0, x1 - x0, y1 - y0];
            // The corners an extension ends in are rounded by as much as it
            // reached (at most half the piece across): the rounding stays
            // inside the extension, so the member still covers all of
            // itself, and it gives way to the other's own edge and corners
            // where the two meet the outline (a square corner there would
            // tie with the other's distance along a diagonal and draw it).
            // But where the member's side is flush with the other's (a sheet
            // as wide as the island it hangs from), the extension's side
            // runs on along the other's straight side, and its corner is
            // rounded no further than the extension reaches beyond the
            // other's own corner at the joined side: else the two rounded
            // corners would overlap along the common side, both falling
            // short of it, and leave a notch there. (The bevel's field keeps
            // its rounding.)
            // As for a region, the bevel follows a rounder outline
            // elsewhere.
            let across = 0.5 * rect[2].min(rect[3]);
            let ended = |r: [f32; 4], capped: bool| -> [f32; 4] {
                std::array::from_fn(|c| match (ends[c], cap[c]) {
                    (Some(by), Some(most)) if capped => by.min(across).min(most),
                    (Some(by), _) => by.min(across),
                    (None, _) => r[c],
                })
            };
            GroupMember {
                rect,
                radii: ended(radii, true),
                bevel_radii: ended(clamp_radii(radii.map(|r| r.max(band)), w, h), false),
                fillet,
            }
        })
        .collect()
}

/// One step of a frame with glass.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanStep {
    /// Compose these quads (the first step clears the working image).
    Compose(Range<usize>),
    /// Take this capture.
    Capture(usize),
    /// Draw these glass instances.
    Glass(Range<u32>),
}

/// The order of work for one frame with glass.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LayerPlan {
    pub steps: Vec<PlanStep>,
    pub captures: Vec<Capture>,
    /// For each capture, the quad it is taken right below.
    pub capture_points: Vec<usize>,
    /// Every glass region, in drawing order.
    pub regions: Vec<GlassRegion>,
    /// For each region, the capture it reads (none in high contrast).
    pub region_capture: Vec<Option<usize>>,
    /// For each region, the quad it is under.
    pub region_quad: Vec<usize>,
}

/// Plans a frame: where the compose pass pauses for glass, and which
/// captures are taken. `quads` are the surfaces' areas (x, y, width, height)
/// in drawing order and `glass[i]` the regions under surface `i`.
pub fn plan_layers(
    quads: &[[f32; 4]],
    glass: &[&[GlassRegion]],
    output: (u32, u32),
    high_contrast: bool,
) -> LayerPlan {
    let screen = [0.0, 0.0, output.0 as f32, output.1 as f32];
    let mut plan = LayerPlan::default();
    // What was drawn since the latest capture.
    let mut dirty: Vec<[f32; 4]> = Vec::new();
    let mut current: Option<usize> = None;
    let mut next_quad = 0;

    for (i, regions) in glass.iter().enumerate() {
        if regions.is_empty() {
            continue;
        }
        let first = plan.steps.is_empty();
        if first || next_quad < i {
            plan.steps.push(PlanStep::Compose(next_quad..i));
        }
        for q in &quads[next_quad..i] {
            dirty.push([q[0], q[1], q[0] + q[2], q[1] + q[3]]);
        }
        next_quad = i;

        if !high_contrast {
            let mut sample: Option<[f32; 4]> = None;
            let mut depends: Option<[f32; 4]> = None;
            let mut steps = 0;
            for r in regions.iter() {
                if let Some(a) = intersect(r.sample_area(), screen) {
                    sample = Some(sample.map_or(a, |s| union(s, a)));
                }
                if let Some(a) = intersect(r.dependency_area(), screen) {
                    depends = Some(depends.map_or(a, |s| union(s, a)));
                }
                steps |= r.steps();
            }
            let (Some(sample), Some(depends)) = (sample, depends) else {
                // Entirely off screen: nothing to draw.
                continue;
            };
            let reusable =
                current.is_some() && !dirty.iter().any(|d| intersect(*d, depends).is_some());
            match current {
                Some(c) if reusable || plan.captures.len() >= MAX_CAPTURES => {
                    let capture = &mut plan.captures[c];
                    capture.area = union(capture.area, sample);
                    capture.steps |= steps;
                }
                _ => {
                    plan.captures.push(Capture {
                        area: sample,
                        steps,
                    });
                    plan.capture_points.push(i);
                    let c = plan.captures.len() - 1;
                    plan.steps.push(PlanStep::Capture(c));
                    current = Some(c);
                    dirty.clear();
                }
            }
        }

        let start = plan.regions.len() as u32;
        plan.regions.extend(regions.iter().cloned());
        plan.region_quad
            .extend(std::iter::repeat_n(i, regions.len()));
        plan.region_capture.extend(std::iter::repeat_n(
            current.filter(|_| !high_contrast),
            regions.len(),
        ));
        plan.steps
            .push(PlanStep::Glass(start..plan.regions.len() as u32));
        for r in regions.iter() {
            dirty.push(r.bounds);
        }
    }
    if plan.steps.is_empty() || next_quad < quads.len() {
        plan.steps.push(PlanStep::Compose(next_quad..quads.len()));
    }
    plan
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Instance {
    rect: [f32; 4],
    bounds: [f32; 4],
    radii: [f32; 4],
    bevel_radii: [f32; 4],
    optics: [f32; 4],
    tint: [f32; 4],
    light: [f32; 4],
    frost: [f32; 4],
    clip_rect: [f32; 4],
    clip_radii: [f32; 4],
    tone: [f32; 4],
    /// The group's first member in the members buffer and their count (0:
    /// a plain region); for a mask, its texels wide and high.
    group: [f32; 4],
}

/// A group member as the shader reads it from the storage buffer.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Member {
    rect: [f32; 4],
    radii: [f32; 4],
    bevel_radii: [f32; 4],
    /// x: the fillet.
    extra: [f32; 4],
}

impl Member {
    fn new(m: &GroupMember) -> Self {
        Self {
            rect: m.rect,
            radii: m.radii,
            bevel_radii: m.bevel_radii,
            extra: [m.fillet, 0.0, 0.0, 0.0],
        }
    }
}

/// Room for this many members at first; the buffer grows as needed.
const MEMBERS_AT_FIRST: u64 = 64;

/// A client shader's values in one frame (`limen_Custom` in
/// `effects::material`'s prelude).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct CustomUniform {
    origin: [f32; 4],
    values: [f32; 4],
    reach: [f32; 4],
    bits: [u32; 4],
    params: [[f32; 4]; crate::protocol::materials::PARAMETERS],
}

/// Uniform slots of client shaders are this far apart (the dynamic offset
/// alignment every device supports).
const CUSTOM_STRIDE: u64 = std::mem::size_of::<CustomUniform>().next_multiple_of(256) as u64;
/// Room for this many client-shader regions at first; it grows as needed.
const CUSTOM_AT_FIRST: u64 = 16;

impl CustomUniform {
    fn new(r: &GlassRegion, c: &CustomDraw, size: (u32, u32)) -> Self {
        let (pointer, has) = match c.pointer {
            Some(p) => (p, 1.0),
            None => ([0.0; 2], 0.0),
        };
        Self {
            origin: [
                r.rect[0],
                r.rect[1],
                r.scale.max(1e-3),
                r.sigma.min(MAX_SIGMA),
            ],
            values: [c.time, has, pointer[0], pointer[1]],
            reach: r.reach(size),
            bits: [c.flags, r.top_step(), 0, 0],
            params: c.params,
        }
    }
}

/// A client's material shader made into a pipeline.
#[derive(Debug)]
struct CustomProgram {
    source: std::sync::Arc<str>,
    info: ProgramInfo,
    pipeline: wgpu::RenderPipeline,
}

/// The time pairs of one frame: how many a frame may hold.
const WATCH_PAIRS: u32 = 32;
/// Frames whose times are being read back at most.
const WATCH_IN_FLIGHT: usize = 4;
/// The frames of a shader the watchdog looks back on...
pub const WATCH_WINDOW: usize = 10;
/// ...and how many of them over the budget switch it off.
pub const WATCH_STRIKES: usize = 3;
/// Window shaders (`scene::fx`) are watched under their id with this bit
/// set, apart from the clients' material shaders.
pub const WINDOW_SHADER_IDS: u64 = 1 << 63;
/// Hooks' effect shaders (`window_effects`) under their kind's index with
/// this bit set.
pub const HOOK_SHADER_IDS: u64 = 1 << 62;
/// The GPU time a shader's draws may take in one frame.
pub const DEFAULT_BUDGET: std::time::Duration = std::time::Duration::from_millis(6);

/// One frame's times on their way back from the GPU.
#[derive(Debug)]
struct Pending {
    buffer: wgpu::Buffer,
    /// The shader of each pair of timestamps.
    programs: Vec<u64>,
    /// 0 waiting, 1 mapped, 2 failed.
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
    submitted: bool,
}

/// The watchdog's measurements: the GPU's timestamps at the start and end
/// of each client shader's render pass (where the device has
/// `TIMESTAMP_QUERY`), read back without waiting, summed per shader and
/// frame, and held against the budget.
#[derive(Debug)]
pub struct Watch {
    queries: Option<wgpu::QuerySet>,
    resolve: Option<wgpu::Buffer>,
    /// Nanoseconds per tick.
    period: f64,
    /// This frame's pairs: the shader of each.
    pairs: Vec<u64>,
    pending: Vec<Pending>,
    spare: Vec<wgpu::Buffer>,
    /// Per shader: whether each of its last frames went over the budget.
    history: std::collections::HashMap<u64, std::collections::VecDeque<bool>>,
    pub budget: std::time::Duration,
    /// Frames of shaders measured, and how many went over (tests, logs).
    pub measured: u64,
    pub over: u64,
    /// The longest one measured.
    pub longest: std::time::Duration,
}

impl Watch {
    fn new(gpu: &crate::render::GpuDevice) -> Self {
        let timed = gpu
            .device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY);
        let queries = timed.then(|| {
            gpu.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("material shader timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: 2 * WATCH_PAIRS,
            })
        });
        let resolve = timed.then(|| {
            crate::render::accounting::buffer(
                &gpu.device,
                crate::render::accounting::Kind::Material,
                "material pass",
                "material shader timestamps",
                &wgpu::BufferDescriptor {
                    label: None,
                    size: u64::from(2 * WATCH_PAIRS) * 8,
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                },
            )
        });
        Self {
            queries,
            resolve,
            period: f64::from(gpu.queue.get_timestamp_period()),
            pairs: Vec::new(),
            pending: Vec::new(),
            spare: Vec::new(),
            history: std::collections::HashMap::new(),
            budget: DEFAULT_BUDGET,
            measured: 0,
            over: 0,
            longest: std::time::Duration::ZERO,
        }
    }

    /// Whether the device can time shaders at all.
    pub fn available(&self) -> bool {
        self.queries.is_some()
    }

    /// The timestamps of a pass drawing `program`, if one is free.
    pub(crate) fn pair(&mut self, program: u64) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        let queries = self.queries.as_ref()?;
        if self.pairs.len() as u32 >= WATCH_PAIRS || self.pending.len() >= WATCH_IN_FLIGHT {
            return None;
        }
        let i = 2 * self.pairs.len() as u32;
        self.pairs.push(program);
        Some(wgpu::RenderPassTimestampWrites {
            query_set: queries,
            beginning_of_pass_write_index: Some(i),
            end_of_pass_write_index: Some(i + 1),
        })
    }

    /// Records the read-back of this frame's pairs.
    fn end_frame(&mut self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder) {
        let (Some(queries), Some(resolve)) = (&self.queries, &self.resolve) else {
            return;
        };
        if self.pairs.is_empty() {
            return;
        }
        let n = self.pairs.len() as u32;
        encoder.resolve_query_set(queries, 0..2 * n, resolve, 0);
        let buffer = self.spare.pop().unwrap_or_else(|| {
            crate::render::accounting::buffer(
                device,
                crate::render::accounting::Kind::Material,
                "material pass",
                "material shader timestamps readback",
                &wgpu::BufferDescriptor {
                    label: None,
                    size: u64::from(2 * WATCH_PAIRS) * 8,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
            )
        });
        encoder.copy_buffer_to_buffer(resolve, 0, &buffer, 0, u64::from(2 * n) * 8);
        self.pending.push(Pending {
            buffer,
            programs: std::mem::take(&mut self.pairs),
            state: Default::default(),
            submitted: false,
        });
    }

    /// The frame was submitted: its times are read back when the GPU is
    /// done with it.
    pub fn submitted(&mut self) {
        for p in self.pending.iter_mut().filter(|p| !p.submitted) {
            p.submitted = true;
            let state = p.state.clone();
            p.buffer
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    let v = if result.is_ok() { 1 } else { 2 };
                    state.store(v, std::sync::atomic::Ordering::Release);
                });
        }
    }

    /// The frame was not submitted (the GPU rejected it): its pairs go.
    pub fn forget_unsubmitted(&mut self) {
        self.pairs.clear();
        self.pending.retain(|p| p.submitted);
    }

    /// The times read back since the last call, each frame's summed per
    /// shader and held against the budget: the shaders that went over it
    /// in [`WATCH_STRIKES`] of their last [`WATCH_WINDOW`] frames.
    pub fn collect(&mut self) -> Vec<u64> {
        let mut out = Vec::new();
        let mut k = 0;
        while k < self.pending.len() {
            let state = self.pending[k]
                .state
                .load(std::sync::atomic::Ordering::Acquire);
            if state == 0 {
                k += 1;
                continue;
            }
            let p = self.pending.remove(k);
            if state != 1 {
                continue;
            }
            let bytes = 2 * p.programs.len() as u64 * 8;
            let ticks: Option<Vec<u64>> = p
                .buffer
                .slice(..bytes)
                .get_mapped_range()
                .ok()
                .map(|data| bytemuck::cast_slice::<u8, u64>(&data).to_vec());
            p.buffer.unmap();
            let Some(ticks) = ticks else {
                continue;
            };
            let mut sums: Vec<(u64, std::time::Duration)> = Vec::new();
            for (i, program) in p.programs.iter().enumerate() {
                let ns = ticks[2 * i + 1].saturating_sub(ticks[2 * i]) as f64 * self.period;
                let d = std::time::Duration::from_nanos(ns as u64);
                match sums.iter_mut().find(|(q, _)| q == program) {
                    Some((_, t)) => *t += d,
                    None => sums.push((*program, d)),
                }
            }
            self.spare.push(p.buffer);
            for (program, d) in sums {
                self.measured += 1;
                self.longest = self.longest.max(d);
                let over = d > self.budget;
                self.over += u64::from(over);
                tracing::debug!(program, time = ?d, over, "material shader timed");
                let h = self.history.entry(program).or_default();
                h.push_back(over);
                while h.len() > WATCH_WINDOW {
                    h.pop_front();
                }
                if h.iter().filter(|o| **o).count() >= WATCH_STRIKES {
                    self.history.remove(&program);
                    out.push(program);
                }
            }
        }
        out
    }

    /// A shader went: its history goes too.
    fn forget(&mut self, program: u64) {
        self.history.remove(&program);
    }
}

/// What a frame drew of client shaders.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CustomShown {
    /// An animated one that is not paced was drawn: frames keep coming.
    /// (A paced one, version 6, is among `drawn`: a frame at its steps.)
    pub animated: bool,
    /// One that reads the pointer is on the output (drawn or not): a
    /// pointer motion asks for a frame.
    pub pointer: bool,
    /// The shaders drawn.
    pub drawn: Vec<u64>,
}

/// The material pass's shader: material.wgsl with the masks' entry points.
const MATERIAL_WITH_MASKS: &str = concat!(
    include_str!("../shaders/material.wgsl"),
    "\n",
    include_str!("../shaders/material_mask.wgsl")
);

/// The instance's vertex attributes, as the glass's vertex stage reads them.
const INSTANCE_ATTRIBUTES: [wgpu::VertexAttribute; 12] = wgpu::vertex_attr_array![
    0 => Float32x4,
    1 => Float32x4,
    2 => Float32x4,
    3 => Float32x4,
    4 => Float32x4,
    5 => Float32x4,
    6 => Float32x4,
    7 => Float32x4,
    8 => Float32x4,
    9 => Float32x4,
    10 => Float32x4,
    11 => Float32x4,
];

impl Instance {
    fn new(r: &GlassRegion, first_member: usize) -> Self {
        let (halo_sigma, halo_mix) = r.halo();
        let tint = match r.fill {
            Some(fill) => [fill[0], fill[1], fill[2], 1.0],
            None => r.tint,
        };
        Self {
            rect: r.rect,
            bounds: r.bounds,
            radii: r.radii,
            bevel_radii: r.bevel_radii,
            optics: [r.sigma, r.frost_sigma(), r.depth, r.band],
            tint,
            // A fill has no rim light (a mask's lean fill adds one).
            light: [
                if r.fill.is_some() { 0.0 } else { r.rim[0] },
                r.rim[1],
                r.opacity,
                r.top_step() as f32,
            ],
            frost: [halo_sigma, halo_mix, bevel_tilt(r.depth, r.band), 0.0],
            // A width of 0 means no clip.
            clip_rect: r.clip.map(|c| c.rect).unwrap_or_default(),
            clip_radii: r.clip.map(|c| c.radii).unwrap_or_default(),
            // A fill has no backdrop to tone.
            tone: if r.fill.is_some() {
                NEUTRAL_TONE
            } else {
                r.tone
            },
            group: match r.mask {
                Some(m) => [m.size[0], m.size[1], m.softness, 0.0],
                None => [first_member as f32, r.members.len() as f32, 0.0, 0.0],
            },
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Globals {
    output_size: [f32; 2],
    base_size: [f32; 2],
    pyramid_size: [f32; 2],
    /// The chains' first level (`Pyramid::first_level`).
    chain_first: f32,
    _pad: f32,
}

/// Counters for tests and logs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MaterialStats {
    /// Frames that drew any glass or fill.
    pub frames: u64,
    /// Backdrop captures taken (copy plus ladder).
    pub captures: u64,
    /// Kept captures brought up to date where they changed.
    pub updates: u64,
    /// Blur passes run by those captures.
    pub blur_passes: u64,
    /// Glass regions drawn.
    pub glass_regions: u64,
    /// High-contrast fills drawn.
    pub fills: u64,
    /// Glass regions drawn lean, without a capture (`render::memory`).
    pub lean_regions: u64,
}

/// What the material pass keeps per output: the ladder and the bind group
/// that reads it.
#[derive(Debug)]
pub struct GlassOutputState {
    pyramid: Option<Pyramid>,
    bind_group: Option<wgpu::BindGroup>,
    /// The members buffer `bind_group` was made with.
    members_generation: u64,
    /// The last frame's lone capture, if the pyramid still holds it.
    persisted: Option<Persisted>,
    /// Frames of this output since one last read the full-resolution
    /// levels of the ladder, and since one last had glass at all (see
    /// [`Self::fit`]).
    frames_since_fine: u32,
    frames_since_glass: u32,
    /// The frame time (`FrameView::now`) of the last frame that read the
    /// full-resolution levels, and of the last frame planned.
    fine_at: Option<std::time::Duration>,
    now: std::time::Duration,
}

/// Frames after the last that read the full-resolution levels of the
/// ladder (blur under 2.83 px: the launcher's clear glass, a client shader)
/// for which the pyramid keeps them: a pyramid is not made again for every
/// such glass that comes and goes. Counted in frames, not time: an output
/// that draws nothing keeps what it has (no timer wakes limen for it), and
/// the damage check's reference render, which sees the same frames,
/// decides the same.
pub const FINE_GRACE_FRAMES: u32 = 600;

/// The same grace in time: the full-resolution levels also go at the first
/// frame drawn this long after the last that read them. An output at rest
/// draws a frame now and then (a clock, a cursor's blink stopping): counted
/// in frames alone, levels read once (the lock face's glass) stayed for
/// hours. Still nothing wakes limen for it.
pub const FINE_GRACE_TIME: std::time::Duration = std::time::Duration::from_secs(10);

/// Frames without any glass on the output after which its pyramid goes (a
/// full-screen window over everything, every glass surface closed), counted
/// like [`FINE_GRACE_FRAMES`]: two seconds of a video at 60 Hz, never at
/// rest.
pub const IDLE_GLASS_FRAMES: u32 = 120;

impl Default for GlassOutputState {
    fn default() -> Self {
        Self {
            pyramid: None,
            bind_group: None,
            members_generation: 0,
            persisted: None,
            // Never: a first pyramid has no full-resolution levels unless
            // its frame reads them.
            frames_since_fine: u32::MAX,
            frames_since_glass: 0,
            fine_at: None,
            now: std::time::Duration::ZERO,
        }
    }
}

impl GlassOutputState {
    /// Before a frame's repaint is planned: lets go of the pyramid when it
    /// is of the wrong kind for `plan` (no full-resolution levels where
    /// the frame reads them; full-resolution levels nothing read for
    /// [`FINE_GRACE_FRAMES`] or [`FINE_GRACE_TIME`], whichever comes
    /// first), or no frame had glass for [`IDLE_GLASS_FRAMES`]. The capture
    /// it held is then forgotten, so the frame takes its captures again,
    /// into a pyramid of the right kind made by [`encode_layers`]. With
    /// `always_fine`, every pyramid has them (`MaterialPass::fine_ladder`).
    /// `now` is the frame's time.
    pub fn fit(&mut self, plan: &LayerPlan, always_fine: bool, now: std::time::Duration) {
        self.now = now;
        if always_fine || plan.captures.iter().any(|c| needs_fine(c.steps)) {
            self.frames_since_fine = 0;
            self.fine_at = Some(now);
        } else {
            self.frames_since_fine = self.frames_since_fine.saturating_add(1);
        }
        if plan.captures.is_empty() {
            self.frames_since_glass = self.frames_since_glass.saturating_add(1);
        } else {
            self.frames_since_glass = 0;
        }
        let Some(pyramid) = &self.pyramid else {
            return;
        };
        let stale = if pyramid.fine {
            !self.wants_fine()
        } else {
            self.frames_since_fine == 0
        };
        if stale || self.frames_since_glass > IDLE_GLASS_FRAMES {
            self.release();
        }
    }

    /// Whether a pyramid made now is to have the full-resolution levels.
    fn wants_fine(&self) -> bool {
        let recent = self
            .fine_at
            .is_some_and(|at| self.now.saturating_sub(at) <= FINE_GRACE_TIME);
        self.frames_since_fine <= FINE_GRACE_FRAMES && recent
    }

    /// Lets go of the pyramid and what reads it; the next capture is taken
    /// again into a new one.
    pub fn release(&mut self) {
        self.pyramid = None;
        self.bind_group = None;
        self.persisted = None;
    }

    /// Whether it holds a pyramid, and whether that has the
    /// full-resolution levels (tests).
    pub fn pyramid_kind(&self) -> Option<bool> {
        self.pyramid.as_ref().map(|p| p.fine)
    }

    /// The capture the last frame left in the pyramid.
    pub fn persisted(&self) -> Option<&Persisted> {
        self.persisted.as_ref()
    }

    /// Forgets it: the next capture is taken again.
    pub fn forget_capture(&mut self) {
        self.persisted = None;
    }
}

/// Pipelines, layouts and buffers of the material pass; one per renderer.
#[derive(Debug)]
pub struct MaterialPass {
    glass_pipeline: wgpu::RenderPipeline,
    fill_pipeline: wgpu::RenderPipeline,
    /// Regions in the shape of a mask (version 7): the second bind group's
    /// layout (the mask's field and its sampler), the pipelines, and each
    /// mask's texture.
    mask_layout: wgpu::BindGroupLayout,
    mask_glass_pipeline: wgpu::RenderPipeline,
    mask_fill_pipeline: wgpu::RenderPipeline,
    mask_sampler: wgpu::Sampler,
    masks: std::collections::HashMap<u64, MaskTexture>,
    /// The usable ones, for building glass.
    pub mask_info: std::collections::HashMap<u64, MaskInfo>,
    glass_layout: wgpu::BindGroupLayout,
    globals: wgpu::Buffer,
    fill_group: wgpu::BindGroup,
    sampler: wgpu::Sampler,
    instances: Option<wgpu::Buffer>,
    fill_layout: wgpu::BindGroupLayout,
    /// The members of every group drawn this frame.
    members: wgpu::Buffer,
    /// Counts the members buffers made: a bind group made with an older
    /// one is made again.
    members_generation: u64,
    /// High-contrast mode: fills instead of glass, no backdrop.
    pub high_contrast: bool,
    /// The card is short of memory (`render::memory`): glass is drawn
    /// without a capture, its tint over what is behind, for this frame.
    pub lean: bool,
    /// Every ladder with its full-resolution levels, read or not (tests:
    /// the picture is the same without them).
    pub fine_ladder: bool,
    pub stats: MaterialStats,
    /// Client shaders (version 5): the second bind group's layout, the
    /// pipelines' layout, the uniforms and their bind group.
    custom_layout: wgpu::BindGroupLayout,
    custom_pipeline_layout: wgpu::PipelineLayout,
    custom_uniforms: wgpu::Buffer,
    custom_group: wgpu::BindGroup,
    /// The uniform slot of each region uploaded, for client shaders.
    custom_slots: Vec<Option<u32>>,
    programs: std::collections::HashMap<u64, CustomProgram>,
    /// The usable ones, for building glass.
    pub program_info: std::collections::HashMap<u64, ProgramInfo>,
    /// Shaders with their own outline that are not used (failed, switched
    /// off): a region of version 6 given one draws nothing.
    pub dark: std::collections::HashSet<u64>,
    pub watch: Watch,
    /// What the frame being encoded draws of client shaders.
    pub shown: CustomShown,
    /// The frame's time, pointer and reduced motion, set by the compositor
    /// before it renders an output (`GlassContext`).
    pub frame: MaterialFrame,
}

/// The compositor's state a frame's client shaders read.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MaterialFrame {
    /// The frame's time on the backend's clock.
    pub now: std::time::Duration,
    /// The pointer, global logical coordinates.
    pub pointer: Option<[f64; 2]>,
    pub reduced_motion: bool,
}

impl MaterialPass {
    pub fn new(gpu: &crate::render::GpuDevice) -> Self {
        let device = &gpu.device;
        // The masks' entry points read a second bind group of their own, so
        // they are not in material.wgsl, which client shaders include.
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("material"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(MATERIAL_WITH_MASKS)),
        });
        let uniform = wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let texture = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let storage = wgpu::BindGroupLayoutEntry {
            binding: 5,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let glass_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("material glass"),
            entries: &[
                uniform,
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                texture(2),
                texture(3),
                texture(4),
                storage,
            ],
        });
        let fill_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("material fill"),
            entries: &[uniform, storage],
        });
        let mask_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("material mask"),
            entries: &[
                texture(0),
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline = |layout: &wgpu::BindGroupLayout, entry: &str| {
            let with_mask = entry.ends_with("_mask");
            let layouts = [Some(layout), Some(&mask_layout)];
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("material"),
                bind_group_layouts: if with_mask {
                    &layouts[..]
                } else {
                    &layouts[..1]
                },
                immediate_size: 0,
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("limen_vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<Instance>() as u64,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &INSTANCE_ATTRIBUTES,
                    })],
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: WORKING_FORMAT,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let glass_pipeline = pipeline(&glass_layout, "limen_fs_glass");
        let fill_pipeline = pipeline(&fill_layout, "limen_fs_fill");
        let mask_glass_pipeline = pipeline(&glass_layout, "limen_fs_glass_mask");
        let mask_fill_pipeline = pipeline(&fill_layout, "limen_fs_fill_mask");
        // The field between texels is linear: the outline falls between them.
        let mask_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("material mask"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let custom_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("material shader"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(
                        std::mem::size_of::<CustomUniform>() as u64
                    ),
                },
                count: None,
            }],
        });
        let custom_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("material shader"),
                bind_group_layouts: &[Some(&glass_layout), Some(&custom_layout)],
                immediate_size: 0,
            });
        let custom_uniforms = Self::custom_buffer(device, CUSTOM_AT_FIRST);
        let custom_group = Self::custom_group(device, &custom_layout, &custom_uniforms);
        let globals = crate::render::accounting::buffer(
            device,
            crate::render::accounting::Kind::Material,
            "material pass",
            "material globals",
            &wgpu::BufferDescriptor {
                label: None,
                size: std::mem::size_of::<Globals>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
        );
        let members = Self::members_buffer(device, MEMBERS_AT_FIRST);
        let fill_group = Self::fill_group(device, &fill_layout, &globals, &members);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("backdrop"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        Self {
            glass_pipeline,
            fill_pipeline,
            mask_layout,
            mask_glass_pipeline,
            mask_fill_pipeline,
            mask_sampler,
            masks: std::collections::HashMap::new(),
            mask_info: std::collections::HashMap::new(),
            glass_layout,
            globals,
            fill_group,
            sampler,
            instances: None,
            fill_layout,
            members,
            members_generation: 0,
            high_contrast: false,
            lean: false,
            fine_ladder: false,
            stats: MaterialStats::default(),
            custom_layout,
            custom_pipeline_layout,
            custom_uniforms,
            custom_group,
            custom_slots: Vec::new(),
            programs: std::collections::HashMap::new(),
            program_info: std::collections::HashMap::new(),
            dark: std::collections::HashSet::new(),
            watch: Watch::new(gpu),
            shown: CustomShown::default(),
            frame: MaterialFrame::default(),
        }
    }

    fn custom_buffer(device: &wgpu::Device, count: u64) -> wgpu::Buffer {
        crate::render::accounting::buffer(
            device,
            crate::render::accounting::Kind::Material,
            "material pass",
            "material shader uniforms",
            &wgpu::BufferDescriptor {
                label: None,
                size: count * CUSTOM_STRIDE,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
        )
    }

    fn custom_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        buffer: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("material shader"),
            layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer,
                    offset: 0,
                    size: wgpu::BufferSize::new(std::mem::size_of::<CustomUniform>() as u64),
                }),
            }],
        })
    }

    /// Makes client shader `id`'s pipeline from a module
    /// `effects::material::wrap` gave, inside an error scope: a module the
    /// device refuses is an error, and `id` has none.
    pub fn set_program(
        &mut self,
        gpu: &crate::render::GpuDevice,
        id: u64,
        source: std::sync::Arc<str>,
        info: ProgramInfo,
    ) -> Result<(), String> {
        self.remove_program(id);
        let device = &gpu.device;
        let scope = crate::render::errors::Scope::push(device);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("material shader"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(&source)),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("material shader"),
            layout: Some(&self.custom_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some(crate::render::effects::material::VERTEX_ENTRY),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Instance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &INSTANCE_ATTRIBUTES,
                })],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some(if info.outline {
                    crate::render::effects::material::OUTLINE_FRAGMENT_ENTRY
                } else {
                    crate::render::effects::material::FRAGMENT_ENTRY
                }),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: WORKING_FORMAT,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let errors = scope.pop();
        if !errors.is_empty() {
            return Err(errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "));
        }
        self.programs.insert(
            id,
            CustomProgram {
                source,
                info,
                pipeline,
            },
        );
        self.program_info.insert(id, info);
        Ok(())
    }

    /// Client shader `id` is not drawn any more (gone, or switched off):
    /// its regions are drawn as built-in glass.
    pub fn remove_program(&mut self, id: u64) {
        self.programs.remove(&id);
        self.program_info.remove(&id);
        self.watch.forget(id);
    }

    /// The client shaders' modules, to make them again on a new device.
    pub fn program_sources(&self) -> Vec<(u64, std::sync::Arc<str>, ProgramInfo)> {
        self.programs
            .iter()
            .map(|(id, p)| (*id, p.source.clone(), p.info))
            .collect()
    }

    /// How many client shaders have a pipeline.
    pub fn programs(&self) -> usize {
        self.programs.len()
    }

    /// Makes mask `id`'s texture from its field (version 7), inside an
    /// error scope: a texture the device refuses is an error, and `id` has
    /// none.
    pub fn set_mask(
        &mut self,
        gpu: &crate::render::GpuDevice,
        id: u64,
        field: std::sync::Arc<crate::render::mask::Field>,
    ) -> Result<(), String> {
        self.remove_mask(id);
        let device = &gpu.device;
        let scope = crate::render::errors::Scope::push(device);
        let size = wgpu::Extent3d {
            width: field.width,
            height: field.height,
            depth_or_array_layers: 1,
        };
        let texture = crate::render::accounting::texture(
            device,
            crate::render::accounting::Kind::Material,
            "material pass",
            "material mask",
            &wgpu::TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: if field.heights.is_empty() {
                    wgpu::TextureFormat::R16Float
                } else {
                    wgpu::TextureFormat::Rg16Float
                },
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            },
        );
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(&field.texture_texels()),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(if field.heights.is_empty() { 2 } else { 4 } * field.width),
                rows_per_image: Some(field.height),
            },
            size,
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("material mask"),
            layout: &self.mask_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.mask_sampler),
                },
            ],
        });
        let errors = scope.pop();
        if !errors.is_empty() {
            return Err(errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "));
        }
        self.mask_info.insert(
            id,
            MaskInfo {
                width: field.width,
                height: field.height,
                depth: field.depth,
                softness: field.softness,
            },
        );
        self.masks.insert(
            id,
            MaskTexture {
                field,
                bind_group,
                _texture: texture,
            },
        );
        Ok(())
    }

    /// Mask `id` is gone: its regions draw nothing. Whether it had a
    /// texture.
    pub fn remove_mask(&mut self, id: u64) -> bool {
        self.mask_info.remove(&id);
        self.masks.remove(&id).is_some()
    }

    /// The masks' fields, to make them again on a new device.
    pub fn mask_fields(&self) -> Vec<(u64, std::sync::Arc<crate::render::mask::Field>)> {
        self.masks
            .iter()
            .map(|(id, m)| (*id, m.field.clone()))
            .collect()
    }

    /// How many masks have a texture.
    pub fn masks(&self) -> usize {
        self.masks.len()
    }

    fn members_buffer(device: &wgpu::Device, count: u64) -> wgpu::Buffer {
        crate::render::accounting::buffer(
            device,
            crate::render::accounting::Kind::Material,
            "material pass",
            "material group members",
            &wgpu::BufferDescriptor {
                label: None,
                size: count * std::mem::size_of::<Member>() as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
        )
    }

    fn fill_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        globals: &wgpu::Buffer,
        members: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("material fill"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: globals.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: members.as_entire_binding(),
                },
            ],
        })
    }

    fn upload(
        &mut self,
        gpu: &crate::render::GpuDevice,
        globals: Globals,
        regions: &[GlassRegion],
    ) {
        gpu.queue
            .write_buffer(&self.globals, 0, bytemuck::bytes_of(&globals));
        let mut members: Vec<Member> = Vec::new();
        let instances: Vec<Instance> = regions
            .iter()
            .map(|r| {
                let first = members.len();
                members.extend(r.members.iter().map(Member::new));
                Instance::new(r, first)
            })
            .collect();
        if !members.is_empty() {
            let bytes: &[u8] = bytemuck::cast_slice(&members);
            if self.members.size() < bytes.len() as u64 {
                let count = (members.len() as u64).next_power_of_two();
                self.members = Self::members_buffer(&gpu.device, count);
                self.members_generation += 1;
                self.fill_group =
                    Self::fill_group(&gpu.device, &self.fill_layout, &self.globals, &self.members);
            }
            gpu.queue.write_buffer(&self.members, 0, bytes);
        }
        // Client shaders' values, a slot each.
        let size = (globals.output_size[0] as u32, globals.output_size[1] as u32);
        self.custom_slots.clear();
        let mut customs: Vec<CustomUniform> = Vec::new();
        for r in regions {
            match &r.custom {
                Some(c) => {
                    self.custom_slots.push(Some(customs.len() as u32));
                    customs.push(CustomUniform::new(r, c, size));
                }
                None => self.custom_slots.push(None),
            }
        }
        if !customs.is_empty() {
            let need = customs.len() as u64 * CUSTOM_STRIDE;
            if self.custom_uniforms.size() < need {
                let count = (customs.len() as u64).next_power_of_two();
                self.custom_uniforms = Self::custom_buffer(&gpu.device, count);
                self.custom_group =
                    Self::custom_group(&gpu.device, &self.custom_layout, &self.custom_uniforms);
            }
            let mut bytes = vec![0u8; need as usize];
            for (i, c) in customs.iter().enumerate() {
                let at = i * CUSTOM_STRIDE as usize;
                bytes[at..at + std::mem::size_of::<CustomUniform>()]
                    .copy_from_slice(bytemuck::bytes_of(c));
            }
            gpu.queue.write_buffer(&self.custom_uniforms, 0, &bytes);
        }
        let bytes: &[u8] = bytemuck::cast_slice(&instances);
        if bytes.is_empty() {
            return;
        }
        let fits = self
            .instances
            .as_ref()
            .is_some_and(|b| b.size() >= bytes.len() as u64);
        if !fits {
            self.instances = Some(crate::render::accounting::buffer(
                &gpu.device,
                crate::render::accounting::Kind::Material,
                "material pass",
                "material regions",
                &wgpu::BufferDescriptor {
                    label: None,
                    size: (bytes.len() as u64).next_power_of_two().max(1024),
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
            ));
        }
        gpu.queue
            .write_buffer(self.instances.as_ref().unwrap(), 0, bytes);
    }

    /// Records the regions `range` (as uploaded), each inside its scissor
    /// rectangles; returns how many were drawn anywhere. Built-in glass
    /// goes in runs, one render pass each; a region with a client's shader
    /// is a pass of its own with that shader's pipeline, timed by the
    /// watchdog where the device has timestamps.
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        glass_group: Option<&wgpu::BindGroup>,
        fill: bool,
        range: Range<u32>,
        regions: &[GlassRegion],
        scissors: &Scissors,
        size: (u32, u32),
        stats: &mut FrameStats,
    ) -> u64 {
        if range.clone().all(|g| scissors.of(g as usize).is_empty()) {
            return 0;
        }
        // The client shader a region is drawn with, if any.
        let program_of = |programs: &std::collections::HashMap<u64, CustomProgram>, g: u32| {
            if fill {
                return None;
            }
            let c = regions[g as usize].custom.as_ref()?;
            programs.contains_key(&c.program).then_some(c.program)
        };
        let mut drawn = 0;
        let mut g = range.start;
        while g < range.end {
            let program = program_of(&self.programs, g);
            let mut end = g + 1;
            if program.is_none() {
                while end < range.end && program_of(&self.programs, end).is_none() {
                    end += 1;
                }
            }
            if (g..end).all(|k| scissors.of(k as usize).is_empty()) {
                g = end;
                continue;
            }
            let timestamp_writes = match program {
                Some(id) => self.watch.pair(id),
                None => None,
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("material"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                timestamp_writes,
                ..Default::default()
            });
            stats.pass();
            // Whether the pass has a mask's pipeline set (version 7).
            let mut masked = false;
            match program.and_then(|id| self.programs.get(&id)) {
                Some(p) => {
                    let slot = self.custom_slots[g as usize].unwrap_or(0);
                    pass.set_pipeline(&p.pipeline);
                    pass.set_bind_group(
                        1,
                        &self.custom_group,
                        &[(u64::from(slot) * CUSTOM_STRIDE) as u32],
                    );
                }
                None if fill => pass.set_pipeline(&self.fill_pipeline),
                None => pass.set_pipeline(&self.glass_pipeline),
            }
            match glass_group {
                Some(group) if !fill => pass.set_bind_group(0, group, &[]),
                _ => pass.set_bind_group(0, &self.fill_group, &[]),
            }
            pass.set_vertex_buffer(0, self.instances.as_ref().unwrap().slice(..));
            for k in g..end {
                let rects = scissors.of(k as usize);
                if rects.is_empty() {
                    continue;
                }
                // A region in the shape of a mask: the mask's pipeline and
                // its field; the next one without, the plain pipeline again.
                // A client shader's region has no mask.
                if program.is_none() {
                    let mask = regions[k as usize].mask.and_then(|m| self.masks.get(&m.id));
                    match mask {
                        Some(m) => {
                            if !masked {
                                pass.set_pipeline(if fill {
                                    &self.mask_fill_pipeline
                                } else {
                                    &self.mask_glass_pipeline
                                });
                                masked = true;
                            }
                            pass.set_bind_group(1, &m.bind_group, &[]);
                        }
                        // Gone since the glass was built: nothing.
                        None if regions[k as usize].mask.is_some() => continue,
                        None if masked => {
                            pass.set_pipeline(if fill {
                                &self.fill_pipeline
                            } else {
                                &self.glass_pipeline
                            });
                            masked = false;
                        }
                        None => {}
                    }
                }
                drawn += 1;
                if let Some(id) = program {
                    let info = self.programs[&id].info;
                    self.shown.animated |= info.animated && info.fps.is_none();
                    if !self.shown.drawn.contains(&id) {
                        self.shown.drawn.push(id);
                    }
                }
                let bounds = Rect::around_bounds(regions[k as usize].bounds);
                for r in rects {
                    if !super::set_scissor(&mut pass, r, size) {
                        continue;
                    }
                    pass.draw(0..4, k..k + 1);
                    stats.draw(bounds.intersect(r).map_or(0, |b| b.area()));
                }
            }
            g = end;
        }
        drawn
    }
}

impl Renderer {
    /// Counters of the material pass.
    pub fn material_stats(&self) -> MaterialStats {
        self.material.stats
    }

    /// How many clients' masks have a texture (version 7).
    pub fn material_masks(&self) -> usize {
        self.material.masks()
    }

    /// The material shaders' watchdog (its budget and what it measured).
    pub fn material_watch(&self) -> &Watch {
        &self.material.watch
    }

    /// How many client material shaders have a pipeline now.
    pub fn material_programs(&self) -> usize {
        self.material.programs()
    }
}

/// The working image of one frame.
#[derive(Debug, Clone, Copy)]
pub struct Working<'a> {
    /// Whose images these are (`render::accounting`).
    pub owner: &'a str,
    pub texture: &'a wgpu::Texture,
    pub view: &'a wgpu::TextureView,
    pub size: (u32, u32),
}

/// What makes a quad hide what is below it: the rectangles where it is
/// drawn fully opaque (opacity 1, alpha 1, no clip edge), in whole pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Cover {
    pub rects: [Rect; 2],
}

impl Cover {
    pub fn iter(&self) -> impl Iterator<Item = &Rect> {
        self.rects.iter().filter(|r| !r.is_empty())
    }
}

/// A capture of the last frame that the next one may use again: the
/// pyramid still holds its ladder, exact wherever its regions sample.
#[derive(Debug, Clone, PartialEq)]
pub struct Persisted {
    pub capture: Capture,
    /// The sample area of each region that read it.
    pub samples: Vec<[f32; 4]>,
    /// The surface it was taken below, and its index in that frame.
    pub point: SurfaceKey,
    pub point_index: usize,
}

/// What happens to a capture in a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// Nothing that is drawn reads it.
    Unneeded,
    /// The last frame's ladder is still exact: drawn from as it is.
    Persisted,
    /// The last frame's ladder, brought up to date where what is behind
    /// the glass changed ([`Repaint::update`]).
    Update,
    /// Taken again ([`Repaint::captures`] says over which area).
    Take,
}

/// What changed, for [`plan_repaint`].
#[derive(Debug, Clone, Copy)]
pub enum Repainting<'a> {
    /// Everything (a first frame, a new size, a reset).
    Full,
    /// These changes; `points` are the surfaces of this frame and
    /// `matched` pairs this frame's surfaces with the last frame's (this,
    /// last).
    Partial {
        changes: &'a Changes,
        matched: &'a [(usize, usize)],
    },
}

/// Which pixels a frame paints, and how: worked out before anything is
/// recorded.
#[derive(Debug, Default)]
pub struct Repaint {
    /// Every pixel repainted (working image), disjoint rectangles.
    pub region: Region,
    pub modes: Vec<CaptureMode>,
    /// What each capture taken covers: its regions that need it.
    pub captures: Vec<Capture>,
    /// Where what is behind a kept capture changed (with
    /// [`CaptureMode::Update`]).
    pub update: Region,
    /// Where each quad is drawn (nowhere if it is hidden or not repainted).
    pub quads: Scissors,
    /// Where each glass region of the plan is drawn.
    pub glass: Scissors,
    /// Where the background is filled in.
    pub fill: Vec<Rect>,
    /// The region is the whole image: the background is cleared instead.
    pub whole: bool,
    /// What the glass state keeps for the next frame.
    pub persisted: Option<Persisted>,
}

/// The pixels a frame repaints, the captures it takes, and where each quad,
/// region and the background are drawn.
///
/// The repainted region starts as what changed. Glass spreads it, until
/// nothing more is added: a capture whose regions read anything repainted
/// (within their sample areas grown by the capture's margin, which bounds
/// every pass of the ladder) is taken again, so the area it copies is
/// repainted too: it must hold, at the capture, exactly what is behind the
/// glass. The one exception is a lone capture whose ladder the last frame
/// left in the pyramid: if nothing changed behind its glass (below the
/// surface it is taken under, within its copy area) and its regions sample
/// the same areas, the regions are drawn from it as it is.
///
/// Then, from the top down: a quad, region or background pixel is drawn
/// only where it is repainted and not hidden by an opaque quad above it
/// that is drawn before anything reads it (a capture reads its copy area,
/// so a capture taken in between makes what is under it visible again). A
/// capture none of whose regions is drawn is not taken.
///
/// So every repainted pixel gets what a full repaint gives it, exactly.
#[allow(clippy::too_many_arguments)]
pub fn plan_repaint(
    repaint: &mut Repaint,
    plan: &LayerPlan,
    dsts: &[[f32; 4]],
    covers: &[Cover],
    keys: &[&SurfaceKey],
    size: (u32, u32),
    damage: Repainting<'_>,
    last: Option<&Persisted>,
) {
    let screen = Rect::of_size(size);
    repaint.region = match damage {
        Repainting::Full => Region::from_rect(screen),
        Repainting::Partial { changes, .. } => changes.region.clipped(&screen),
    };
    repaint.modes.clear();
    repaint
        .modes
        .resize(plan.captures.len(), CaptureMode::Unneeded);
    repaint.persisted = None;

    // The regions of each capture.
    let regions_of = |c: usize| {
        plan.region_capture
            .iter()
            .enumerate()
            .filter(move |(_, rc)| **rc == Some(c))
            .map(|(g, _)| g)
    };
    let copy_rect = |c: usize| plan.captures[c].copy_rect(size);

    // A lone capture the last frame left.
    let mut keep_last = false;
    repaint.update.clear();
    if let (Repainting::Partial { changes, matched }, Some(last), [capture]) =
        (damage, last, plan.captures.as_slice())
    {
        let point = plan.capture_points[0];
        let samples: Vec<[f32; 4]> = regions_of(0)
            .map(|g| plan.regions[g].sample_area())
            .collect();
        let same = last.capture == *capture
            && last.samples == samples
            && keys.get(point) == Some(&&last.point)
            // Nothing crossed the surface it is taken below.
            && matched
                .iter()
                .all(|&(new, old)| (new < point) == (old < last.point_index));
        if same {
            // What changed behind the glass, inside what the capture
            // copies.
            let copy = copy_rect(0);
            for ch in &changes.surfaces {
                let below = ch.new.is_some_and(|n| n < point)
                    || ch.old.is_some_and(|o| o < last.point_index);
                if below {
                    for r in ch.region.rects() {
                        if let Some(x) = r.intersect(&copy) {
                            repaint.update.add(x);
                        }
                    }
                }
            }
            keep_last = true;
            if repaint.update.is_empty() {
                repaint.modes[0] = CaptureMode::Persisted;
            } else {
                // The ladder is brought up to date where it changed; the
                // glass changes where it reads that.
                repaint.modes[0] = CaptureMode::Update;
                let margin = capture_margin(capture.steps);
                for g in regions_of(0) {
                    let region = &plan.regions[g];
                    let bounds = Rect::around_bounds(region.bounds);
                    let reach = (margin + region.depth + 2.0).ceil() as i32;
                    for b in repaint.update.rects().to_vec() {
                        // Inside the image too: `bounds` is clipped only to
                        // the surface, which may reach past the output's
                        // edge.
                        if let Some(x) = b
                            .grow(reach)
                            .intersect(&bounds)
                            .and_then(|x| x.intersect(&screen))
                        {
                            repaint.region.add(x);
                        }
                    }
                }
            }
        }
    }

    // Spread through the glass: a region reading anything repainted is
    // drawn again, from a capture taken again. With several captures in
    // the frame, a capture is taken only for the regions that need it;
    // a lone capture is taken whole, so that the next frame may keep it.
    let several = plan.captures.len() > 1;
    repaint.captures.clear();
    repaint
        .captures
        .extend(plan.captures.iter().map(|c| Capture {
            area: [0.0; 4],
            steps: c.steps,
        }));
    let mut dirty = vec![false; plan.regions.len()];
    let margins: Vec<f32> = plan
        .captures
        .iter()
        .map(|c| capture_margin(c.steps))
        .collect();
    loop {
        let mut grew = false;
        for g in 0..plan.regions.len() {
            let Some(c) = plan.region_capture[g] else {
                continue;
            };
            if dirty[g]
                || matches!(
                    repaint.modes[c],
                    CaptureMode::Persisted | CaptureMode::Update
                )
            {
                continue;
            }
            let reach = Rect::around_bounds(grow(plan.regions[g].sample_area(), margins[c]));
            if !repaint.region.intersects(&reach) {
                continue;
            }
            repaint.modes[c] = CaptureMode::Take;
            grew = true;
            if several {
                dirty[g] = true;
                let sample =
                    intersect(plan.regions[g].sample_area(), screen.bounds()).unwrap_or([0.0; 4]);
                let area = &mut repaint.captures[c].area;
                *area = if *area == [0.0; 4] {
                    sample
                } else {
                    union(*area, sample)
                };
                if let Some(r) = reach.intersect(&screen) {
                    repaint.region.add(r);
                }
            } else {
                for d in regions_of(c) {
                    dirty[d] = true;
                }
                repaint.captures[c].area = plan.captures[c].area;
                repaint.region.add(copy_rect(c));
            }
        }
        if !grew {
            break;
        }
    }
    let taken_rect = |repaint: &Repaint, c: usize| repaint.captures[c].copy_rect(size);

    // From the top down: what is hidden, what is read.
    let rects: Vec<Rect> = repaint.region.rects().to_vec();
    repaint.quads.reset(dsts.len());
    repaint.glass.reset(plan.regions.len());
    let mut cover = Region::new();
    let mut needed = vec![false; plan.captures.len()];
    let mut pieces = Vec::new();
    let mut visible = |area: Rect, cover: &Region, out: &mut Vec<Rect>| {
        for r in &rects {
            let Some(x) = area.intersect(r) else {
                continue;
            };
            pieces.clear();
            cover.subtract_from(&x, &mut pieces);
            if pieces.is_empty() {
                continue;
            }
            // One scissor around what shows, unless that is mostly hidden
            // (a frame's ring of glass round the window that covers it):
            // then the pieces, a draw each.
            let bbox = pieces.iter().fold(Rect::default(), |b, p| b.union(p));
            let shown: u64 = pieces.iter().map(Rect::area).sum();
            if pieces.len() <= 8 && bbox.area() > 2 * shown {
                out.extend(pieces.iter().copied());
            } else {
                out.push(bbox);
            }
        }
    };
    let mut scratch = Vec::new();
    for step in plan.steps.iter().rev() {
        match step {
            PlanStep::Compose(range) => {
                for q in range.clone().rev() {
                    scratch.clear();
                    visible(Rect::around(dsts[q]), &cover, &mut scratch);
                    repaint.quads.set(q, scratch.drain(..));
                    // Never merged into bounding boxes: a cover must not
                    // grow beyond what is opaque. Kept as the opaque
                    // rectangles themselves, overlapping, so that many
                    // overlapping windows do not split it into ever more
                    // pieces. Bounded (less cover only draws more).
                    for c in covers[q].iter() {
                        if cover.rects().len() < 64 && repaint.region.intersects(c) {
                            cover.add_overlapping(*c);
                        }
                    }
                }
            }
            PlanStep::Glass(range) => {
                for g in range.clone().rev() {
                    let g = g as usize;
                    scratch.clear();
                    visible(
                        Rect::around_bounds(plan.regions[g].bounds),
                        &cover,
                        &mut scratch,
                    );
                    if !scratch.is_empty()
                        && let Some(c) = plan.region_capture[g]
                    {
                        needed[c] = true;
                    }
                    repaint.glass.set(g, scratch.drain(..));
                }
            }
            PlanStep::Capture(c) => match repaint.modes[*c] {
                // Kept up to date even when nothing draws from it now, so
                // that the next frame may keep it.
                CaptureMode::Update => {
                    for r in repaint.update.rects() {
                        cover.subtract(r);
                    }
                }
                _ if !needed[*c] => repaint.modes[*c] = CaptureMode::Unneeded,
                CaptureMode::Take => {
                    let r = taken_rect(repaint, *c);
                    cover.subtract(&r);
                }
                _ => {}
            },
        }
    }
    repaint.whole = repaint.region.covers(&screen);
    repaint.fill.clear();
    for r in repaint.region.rects() {
        pieces.clear();
        cover.subtract_from(r, &mut pieces);
        if !pieces.is_empty() {
            repaint
                .fill
                .push(pieces.iter().fold(Rect::default(), |b, p| b.union(p)));
        }
    }

    // What the next frame may use again: a lone capture, taken now or
    // kept, or still exact because nothing changed behind it.
    if let [capture] = plan.captures.as_slice() {
        let keep = match repaint.modes[0] {
            CaptureMode::Take | CaptureMode::Persisted | CaptureMode::Update => true,
            CaptureMode::Unneeded => keep_last,
        };
        if keep && let Some(point) = keys.get(plan.capture_points[0]) {
            repaint.persisted = Some(Persisted {
                capture: *capture,
                samples: regions_of(0)
                    .map(|g| plan.regions[g].sample_area())
                    .collect(),
                point: (*point).clone(),
                point_index: plan.capture_points[0],
            });
        }
    }
}

/// Records the composition of one frame as `plan` and `repaint` say: the
/// background, every surface and the glass under the surfaces that have
/// it, each only where it is repainted and not hidden.
#[allow(clippy::too_many_arguments)]
pub fn encode_layers(
    renderer: &mut Renderer,
    state: &mut GlassOutputState,
    encoder: &mut wgpu::CommandEncoder,
    working: Working<'_>,
    background: LinearRgba,
    quads: &[Quad<'_>],
    plan: &LayerPlan,
    repaint: &Repaint,
    effects: Option<&EffectEncode<'_>>,
) {
    let high_contrast = renderer.material.high_contrast;
    let device = &renderer.gpu.device;
    let takes = repaint.modes.contains(&CaptureMode::Take);
    let mut pyramid = None;
    if takes
        && state
            .pyramid
            .as_ref()
            .is_none_or(|p| p.size != working.size)
    {
        // The old one goes first: the card may need its memory.
        state.pyramid = None;
        state.bind_group = None;
        state.persisted = None;
        let (made, oom) = crate::render::memory::catch_oom(device, || {
            renderer
                .backdrop
                .pyramid(device, working.owner, working.size, state.wants_fine())
        });
        if oom
            || renderer
                .memory
                .take_fault(crate::render::memory::AllocClass::Blur)
        {
            // Nothing invalid is kept: this frame and the next ones draw
            // their glass lean, until the card has room again.
            drop(made);
            renderer.memory.refused(
                crate::render::memory::AllocClass::Blur,
                "a glass capture's images",
            );
            renderer.material.lean = true;
        } else {
            pyramid = Some(made);
        }
    }
    let lean = renderer.material.lean;
    if let Some(pyramid) = pyramid {
        state.pyramid = Some(pyramid);
        state.bind_group = None;
    }
    if lean {
        // No capture is read: what the pyramid holds is not this frame's.
        state.persisted = None;
    }
    renderer
        .compose
        .upload(&renderer.gpu, working.size, background, quads);
    if !plan.regions.is_empty() {
        let padded = state.pyramid.as_ref().map_or(working.size, |p| p.padded);
        let first = state.pyramid.as_ref().map_or(0, Pyramid::first_level);
        let globals = Globals {
            output_size: [working.size.0 as f32, working.size.1 as f32],
            base_size: [working.size.0 as f32, working.size.1 as f32],
            pyramid_size: [padded.0 as f32, padded.1 as f32],
            chain_first: first as f32,
            _pad: 0.0,
        };
        renderer
            .material
            .upload(&renderer.gpu, globals, &plan.regions);
    }
    // Made again for a new pyramid, or a members buffer that grew.
    let device = &renderer.gpu.device;
    if let Some(pyramid) = state.pyramid.as_ref().filter(|_| {
        state.bind_group.is_none()
            || state.members_generation != renderer.material.members_generation
    }) {
        state.members_generation = renderer.material.members_generation;
        state.bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("material glass"),
            layout: &renderer.material.glass_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: renderer.material.globals.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&renderer.material.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&pyramid.base_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&pyramid.a_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&pyramid.b_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: renderer.material.members.as_entire_binding(),
                },
            ],
        }));
    }

    let mut filled = false;
    let mut stats = renderer.material.stats;
    if !plan.regions.is_empty() {
        stats.frames += 1;
    }
    // Animations (`render::effects`): their windows' quads and glass go
    // into the layers, which start transparent; after a window's last quad
    // its shader draws the layers into the working image, and they are
    // cleared for the next one.
    let mut effects_left = effects.map_or(0, |e| e.ends.iter().flatten().count());
    if let Some(e) = effects {
        renderer
            .effects
            .clear_layers(encoder, e.layers, &mut renderer.frame_stats);
    }
    for step in &plan.steps {
        match step {
            PlanStep::Compose(range) => {
                let first = !filled;
                filled = true;
                // Repainting all of it with some background showing: a
                // clear, not a fill (cheaper, also for what is drawn over
                // it).
                let clear =
                    (first && repaint.whole && !repaint.fill.is_empty()).then_some(background);
                let fill: &[Rect] = if first && !repaint.whole {
                    &repaint.fill
                } else {
                    &[]
                };
                let Some(e) = effects else {
                    renderer.compose.draw(
                        encoder,
                        working.view,
                        working.size,
                        clear,
                        fill,
                        range.clone(),
                        quads,
                        &repaint.quads,
                        &mut renderer.frame_stats,
                    );
                    continue;
                };
                if first {
                    renderer.compose.draw(
                        encoder,
                        working.view,
                        working.size,
                        clear,
                        fill,
                        0..0,
                        quads,
                        &repaint.quads,
                        &mut renderer.frame_stats,
                    );
                }
                // Runs of quads with one target, cut after a window's last
                // quad.
                let mut a = range.start;
                while a < range.end {
                    let target = e.targets[a];
                    let mut b = a + 1;
                    while b < range.end && e.targets[b] == target && e.ends[b - 1].is_none() {
                        b += 1;
                    }
                    renderer.compose.draw(
                        encoder,
                        e.view(target).unwrap_or(working.view),
                        working.size,
                        None,
                        &[],
                        a..b,
                        quads,
                        &repaint.quads,
                        &mut renderer.frame_stats,
                    );
                    if let Some(k) = e.ends[b - 1] {
                        // A window shader is timed by the material shaders'
                        // watchdog, under an id of its own range.
                        let id = match e.draws[k].program {
                            Some(id) => WINDOW_SHADER_IDS | id,
                            None => HOOK_SHADER_IDS | e.draws[k].kind.index() as u64,
                        };
                        let timestamps = renderer.material.watch.pair(id);
                        renderer.effects.draw(
                            encoder,
                            working.view,
                            working.size,
                            e.layers,
                            &e.draws[k],
                            &mut renderer.frame_stats,
                            timestamps,
                        );
                        effects_left -= 1;
                        if effects_left > 0 {
                            renderer.effects.clear_layers(
                                encoder,
                                e.layers,
                                &mut renderer.frame_stats,
                            );
                        }
                    }
                    a = b;
                }
            }
            PlanStep::Capture(_) if lean => {}
            PlanStep::Capture(c) => match repaint.modes[*c] {
                CaptureMode::Take => {
                    let pyramid = state.pyramid.as_ref().expect("allocated above");
                    stats.captures += 1;
                    stats.blur_passes += u64::from(renderer.backdrop.encode_capture(
                        encoder,
                        pyramid,
                        working.texture,
                        &repaint.captures[*c],
                        &mut renderer.frame_stats,
                    ));
                }
                CaptureMode::Update => {
                    let Some(pyramid) = state.pyramid.as_ref() else {
                        continue;
                    };
                    stats.updates += 1;
                    stats.blur_passes += u64::from(renderer.backdrop.encode_capture_update(
                        encoder,
                        pyramid,
                        working.texture,
                        &plan.captures[*c],
                        repaint.update.rects(),
                        &mut renderer.frame_stats,
                    ));
                }
                CaptureMode::Persisted | CaptureMode::Unneeded => {}
            },
            PlanStep::Glass(range) => {
                let (fill, group) = if high_contrast || lean {
                    (true, None)
                } else if let Some(group) = &state.bind_group {
                    (false, Some(group))
                } else {
                    continue;
                };
                // Glass of an animated window goes into its layer.
                let view = effects
                    .zip(plan.region_quad.get(range.start as usize))
                    .and_then(|(e, &q)| e.view(e.targets[q]))
                    .unwrap_or(working.view);
                let drawn = renderer.material.draw(
                    encoder,
                    view,
                    group,
                    fill,
                    range.clone(),
                    &plan.regions,
                    &repaint.glass,
                    working.size,
                    &mut renderer.frame_stats,
                );
                if high_contrast {
                    stats.fills += drawn;
                } else if lean {
                    stats.lean_regions += drawn;
                } else {
                    stats.glass_regions += drawn;
                }
            }
        }
    }
    renderer.material.stats = stats;
    // The client shaders' times of this frame, read back once it is done.
    renderer
        .material
        .watch
        .end_frame(&renderer.gpu.device, encoder);
    state.persisted = repaint.persisted.clone();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(x: f32, y: f32, w: f32, h: f32, sigma: f32) -> GlassRegion {
        GlassRegion {
            rect: [x, y, w, h],
            bounds: [x - 1.0, y - 1.0, x + w + 1.0, y + h + 1.0],
            radii: [0.0; 4],
            bevel_radii: [0.0; 4],
            sigma,
            frost: 0.0,
            depth: 0.0,
            band: 0.0,
            tint: [0.0; 4],
            rim: [0.0; 2],
            tone: NEUTRAL_TONE,
            opacity: 1.0,
            clip: None,
            scale: 1.0,
            fill: None,
            members: Vec::new(),
            custom: None,
            mask: None,
        }
    }

    const OUTPUT: (u32, u32) = (1920, 1080);

    fn captures_before(plan: &LayerPlan) -> Vec<usize> {
        // For each Glass step, the index of the capture in force.
        let mut current = None;
        let mut out = Vec::new();
        for step in &plan.steps {
            match step {
                PlanStep::Capture(c) => current = Some(*c),
                PlanStep::Glass(_) => out.push(current.unwrap()),
                PlanStep::Compose(_) => {}
            }
        }
        out
    }

    #[test]
    fn the_bevel_never_folds_the_backdrop() {
        assert_eq!(bevel_tilt(0.0, 20.0), 0.0);
        for (depth, band) in [(2.0, 40.0), (8.0, 24.0), (12.0, 24.0), (16.0, 30.0)] {
            let tilt = bevel_tilt(depth, band);
            assert!(tilt > 0.05 && tilt < 1.0, "{depth}/{band}: {tilt}");
            // The displacement's slope at the edge, where it is steepest.
            let slope = depth * edge_slope(tilt) / band;
            assert!(slope <= MAX_BEVEL_SLOPE + 1e-3, "{depth}/{band}: {slope}");
            assert!(
                slope > MAX_BEVEL_SLOPE - 0.02 || tilt > 0.99,
                "{depth}/{band}: {slope}"
            );
        }
        // Deeper than the band allows: a flat bevel.
        assert_eq!(bevel_tilt(30.0, 24.0), 0.05);
    }

    #[test]
    fn radii_are_clamped_to_fit() {
        assert_eq!(clamp_radii([10.0; 4], 100.0, 50.0), [10.0; 4]);
        assert_eq!(clamp_radii([40.0; 4], 100.0, 50.0), [25.0; 4]);
        let r = clamp_radii([80.0, 40.0, 0.0, 0.0], 100.0, 200.0);
        assert!((r[0] + r[1] - 100.0).abs() < 1e-4);
        assert_eq!(clamp_radii([-3.0, 0.0, 0.0, 0.0], 10.0, 10.0), [0.0; 4]);
    }

    #[test]
    fn no_glass_is_one_compose_step() {
        let quads = [[0.0, 0.0, 100.0, 100.0]; 3];
        let glass: Vec<&[GlassRegion]> = vec![&[], &[], &[]];
        let plan = plan_layers(&quads, &glass, OUTPUT, false);
        assert_eq!(plan.steps, vec![PlanStep::Compose(0..3)]);
    }

    #[test]
    fn glass_is_drawn_between_what_is_behind_and_its_surface() {
        let quads = [
            [0.0, 0.0, 1920.0, 1080.0],
            [100.0, 100.0, 400.0, 300.0],
            [0.0; 4],
        ];
        let bar = [region(100.0, 100.0, 400.0, 40.0, 20.0)];
        let glass: Vec<&[GlassRegion]> = vec![&[], &bar, &[]];
        let plan = plan_layers(&quads, &glass, OUTPUT, false);
        assert_eq!(
            plan.steps,
            vec![
                PlanStep::Compose(0..1),
                PlanStep::Capture(0),
                PlanStep::Glass(0..1),
                PlanStep::Compose(1..3),
            ]
        );
        assert_eq!(plan.captures[0].steps, ladder_steps_between(20.0, 20.0));
    }

    #[test]
    fn glass_at_the_bottom_still_clears_first() {
        let quads = [[0.0, 0.0, 100.0, 100.0]];
        let r = [region(0.0, 0.0, 100.0, 100.0, 4.0)];
        let glass: Vec<&[GlassRegion]> = vec![&r];
        let plan = plan_layers(&quads, &glass, OUTPUT, false);
        assert_eq!(plan.steps[0], PlanStep::Compose(0..0));
        assert_eq!(plan.steps.last(), Some(&PlanStep::Compose(0..1)));
    }

    #[test]
    fn glass_far_from_lower_glass_reuses_the_capture() {
        // Two windows with glass in opposite corners: nothing drawn after
        // the first capture touches what the second glass depends on.
        let quads = [
            [0.0, 0.0, 1920.0, 1080.0],
            [0.0, 0.0, 300.0, 200.0],
            [1500.0, 800.0, 300.0, 200.0],
        ];
        let a = [region(0.0, 0.0, 300.0, 200.0, 8.0)];
        let b = [region(1500.0, 800.0, 300.0, 200.0, 8.0)];
        let glass: Vec<&[GlassRegion]> = vec![&[], &a, &b];
        let plan = plan_layers(&quads, &glass, OUTPUT, false);
        assert_eq!(plan.captures.len(), 1);
        assert_eq!(captures_before(&plan), vec![0, 0]);
        // The one capture covers both.
        let area = plan.captures[0].area;
        assert!(area[0] <= 0.0 && area[2] >= 1800.0);
    }

    #[test]
    fn glass_over_glass_is_captured_again_below_it() {
        // A glass popup over a glass window: the popup sees the window and
        // its glass, so it gets a capture of its own, limited to its area.
        let quads = [
            [0.0, 0.0, 1920.0, 1080.0],
            [200.0, 200.0, 800.0, 600.0],
            [400.0, 400.0, 200.0, 100.0],
        ];
        let window = [region(200.0, 200.0, 800.0, 600.0, 16.0)];
        let popup = [region(400.0, 400.0, 200.0, 100.0, 4.0)];
        let glass: Vec<&[GlassRegion]> = vec![&[], &window, &popup];
        let plan = plan_layers(&quads, &glass, OUTPUT, false);
        assert_eq!(plan.captures.len(), 2);
        assert_eq!(captures_before(&plan), vec![0, 1]);
        assert_eq!(
            plan.steps,
            vec![
                PlanStep::Compose(0..1),
                PlanStep::Capture(0),
                PlanStep::Glass(0..1),
                PlanStep::Compose(1..2),
                PlanStep::Capture(1),
                PlanStep::Glass(1..2),
                PlanStep::Compose(2..3),
            ]
        );
        let second = plan.captures[1];
        assert!(second.area[0] >= 390.0 && second.area[2] <= 610.0);
        assert_eq!(second.steps, ladder_steps_between(4.0, 4.0));
    }

    #[test]
    fn a_window_moving_near_the_glass_forces_a_capture() {
        // Window 2 (no glass) is drawn after the capture for window 1 and
        // overlaps what window 3's glass depends on.
        let quads = [
            [0.0, 0.0, 1920.0, 1080.0],
            [0.0, 0.0, 300.0, 200.0],
            [900.0, 500.0, 200.0, 200.0],
            [1000.0, 600.0, 300.0, 200.0],
        ];
        let a = [region(0.0, 0.0, 300.0, 200.0, 8.0)];
        let c = [region(1000.0, 600.0, 300.0, 200.0, 8.0)];
        let glass: Vec<&[GlassRegion]> = vec![&[], &a, &[], &c];
        let plan = plan_layers(&quads, &glass, OUTPUT, false);
        assert_eq!(plan.captures.len(), 2);
    }

    #[test]
    fn captures_are_limited() {
        let mut quads = vec![[0.0, 0.0, 1920.0, 1080.0]];
        let regions: Vec<[GlassRegion; 1]> = (0..8)
            .map(|i| [region(100.0 + i as f32 * 10.0, 100.0, 400.0, 300.0, 8.0)])
            .collect();
        let mut glass: Vec<&[GlassRegion]> = vec![&[]];
        for r in &regions {
            quads.push([r[0].rect[0], r[0].rect[1], 400.0, 300.0]);
            glass.push(r);
        }
        let plan = plan_layers(&quads, &glass, OUTPUT, false);
        assert_eq!(plan.captures.len(), MAX_CAPTURES);
    }

    #[test]
    fn high_contrast_takes_no_capture() {
        let quads = [[0.0, 0.0, 1920.0, 1080.0], [0.0, 0.0, 300.0, 200.0]];
        let mut r = region(0.0, 0.0, 300.0, 200.0, 8.0);
        r.fill = Some([1.0, 0.0, 0.0]);
        let r = [r];
        let glass: Vec<&[GlassRegion]> = vec![&[], &r];
        let plan = plan_layers(&quads, &glass, OUTPUT, true);
        assert!(plan.captures.is_empty());
        assert!(
            plan.steps
                .iter()
                .all(|s| !matches!(s, PlanStep::Capture(_)))
        );
        assert!(plan.steps.contains(&PlanStep::Glass(0..1)));
    }

    /// Every rectangle a plan draws or repaints lies inside the image.
    fn assert_inside(
        repaint: &Repaint,
        quads: usize,
        regions: usize,
        size: (u32, u32),
        what: &str,
    ) {
        let screen = Rect::of_size(size);
        for r in repaint.region.rects() {
            assert!(
                screen.contains(r),
                "{what}: repainted {r:?} outside {size:?}"
            );
        }
        for q in 0..quads {
            for r in repaint.quads.of(q) {
                assert!(screen.contains(r), "{what}: quad {q} scissor {r:?}");
            }
        }
        for g in 0..regions {
            for r in repaint.glass.of(g) {
                assert!(screen.contains(r), "{what}: glass {g} scissor {r:?}");
            }
        }
        for r in &repaint.fill {
            assert!(screen.contains(r), "{what}: fill {r:?}");
        }
    }

    #[test]
    fn a_kept_capture_updated_near_the_edge_repaints_inside_the_image() {
        // A wallpaper, a terminal at the left edge, and a glass
        // window half off the left edge over it. The glass's capture is
        // kept from the first frame; then the terminal's cursor cell at the
        // edge blinks under the glass.
        let quads = [
            [0.0, 0.0, 1920.0, 1080.0],
            [0.0, 100.0, 600.0, 400.0],
            [-100.0, 80.0, 300.0, 200.0],
        ];
        let window = [region(-100.0, 80.0, 300.0, 200.0, 8.0)];
        let glass: Vec<&[GlassRegion]> = vec![&[], &[], &window];
        let plan = plan_layers(&quads, &glass, OUTPUT, false);
        assert_eq!(plan.captures.len(), 1);
        let keys = [
            SurfaceKey::Cursor(0),
            SurfaceKey::Cursor(1),
            SurfaceKey::Cursor(2),
        ];
        let keys: Vec<&SurfaceKey> = keys.iter().collect();
        let covers = vec![Cover::default(); quads.len()];
        let mut repaint = Repaint::default();
        plan_repaint(
            &mut repaint,
            &plan,
            &quads,
            &covers,
            &keys,
            OUTPUT,
            Repainting::Full,
            None,
        );
        let kept = repaint.persisted.clone().expect("a lone capture is kept");
        let cell = Rect::new(0, 100, 9, 118);
        let changes = Changes {
            region: Region::from_rect(cell),
            surfaces: vec![crate::render::damage::SurfaceChange {
                old: Some(1),
                new: Some(1),
                region: Region::from_rect(cell),
            }],
        };
        let matched = [(0, 0), (1, 1), (2, 2)];
        plan_repaint(
            &mut repaint,
            &plan,
            &quads,
            &covers,
            &keys,
            OUTPUT,
            Repainting::Partial {
                changes: &changes,
                matched: &matched,
            },
            Some(&kept),
        );
        assert_eq!(repaint.modes[0], CaptureMode::Update);
        assert_inside(
            &repaint,
            quads.len(),
            plan.regions.len(),
            OUTPUT,
            "edge update",
        );
        // The glass is still drawn where the cell is.
        assert!(repaint.glass.of(0).iter().any(|r| r.overlaps(&cell)));
    }

    #[test]
    fn plans_stay_inside_the_image() {
        // Random desktops (windows and glass partly off the image, at
        // fractional positions), a first frame in full, then random changes
        // against the kept capture: every repainted rectangle and every
        // scissor lies inside the image.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(n.max(1))) as u32
        };
        let size = (640u32, 360u32);
        for round in 0..400 {
            let count = 2 + next(5) as usize;
            let mut quads = vec![[0.0, 0.0, size.0 as f32, size.1 as f32]];
            let mut regions: Vec<Vec<GlassRegion>> = vec![Vec::new()];
            for _ in 1..count {
                let x = next(900) as f32 - 200.0 + next(4) as f32 * 0.25;
                let y = next(600) as f32 - 150.0 + next(4) as f32 * 0.25;
                let w = 20.0 + next(400) as f32;
                let h = 20.0 + next(300) as f32;
                quads.push([x, y, w, h]);
                regions.push(if next(2) == 0 {
                    vec![region(x, y, w, h, 1.0 + next(30) as f32)]
                } else {
                    Vec::new()
                });
            }
            let glass: Vec<&[GlassRegion]> = regions.iter().map(Vec::as_slice).collect();
            let plan = plan_layers(&quads, &glass, size, false);
            let keys: Vec<SurfaceKey> = (0..count as u32).map(SurfaceKey::Cursor).collect();
            let keys: Vec<&SurfaceKey> = keys.iter().collect();
            let covers: Vec<Cover> = quads
                .iter()
                .map(|q| Cover {
                    rects: [
                        Rect::inside_bounds([q[0], q[1], q[0] + q[2], q[1] + q[3]]),
                        Rect::default(),
                    ],
                })
                .collect();
            let mut repaint = Repaint::default();
            plan_repaint(
                &mut repaint,
                &plan,
                &quads,
                &covers,
                &keys,
                size,
                Repainting::Full,
                None,
            );
            assert_inside(&repaint, count, plan.regions.len(), size, "full");
            let kept = repaint.persisted.clone();
            for _ in 0..4 {
                let changed = 1 + next(count as u32 - 1) as usize;
                let q = quads[changed];
                let x0 = q[0] as i32 + next(q[2] as u32) as i32 - 10;
                let y0 = q[1] as i32 + next(q[3] as u32) as i32 - 10;
                let cell = Rect::new(x0, y0, x0 + 1 + next(40) as i32, y0 + 1 + next(40) as i32);
                let changes = Changes {
                    region: Region::from_rect(cell),
                    surfaces: vec![crate::render::damage::SurfaceChange {
                        old: Some(changed),
                        new: Some(changed),
                        region: Region::from_rect(cell),
                    }],
                };
                let matched: Vec<(usize, usize)> = (0..count).map(|i| (i, i)).collect();
                plan_repaint(
                    &mut repaint,
                    &plan,
                    &quads,
                    &covers,
                    &keys,
                    size,
                    Repainting::Partial {
                        changes: &changes,
                        matched: &matched,
                    },
                    kept.as_ref(),
                );
                assert_inside(
                    &repaint,
                    count,
                    plan.regions.len(),
                    size,
                    &format!("round {round}, {cell:?} of quad {changed}"),
                );
            }
        }
    }

    fn member(rect: [f32; 4], radii: [f32; 4], fillet: f32) -> MemberShape {
        ((rect, radii), fillet)
    }

    #[test]
    fn a_neck_reaches_into_what_it_touches() {
        // An island (radius 12), a neck under it, a sheet under the neck;
        // fillet 10.
        let members = group_members(
            &[
                member([280.0, 20.0, 240.0, 36.0], [12.0; 4], 0.0),
                member([320.0, 56.0, 160.0, 14.0], [0.0; 4], 10.0),
                member([220.0, 70.0, 360.0, 200.0], [16.0; 4], 10.0),
            ],
            12.0,
            1.0,
        );
        // The island is wider than the neck: it stays as it is.
        assert_eq!(members[0].rect, [280.0, 20.0, 240.0, 36.0]);
        assert_eq!(members[0].radii, [12.0; 4]);
        // The neck reaches up through the island but for the fillet (36 −
        // 10), and down into the sheet but for its bottom corners' reach
        // (the fillet 10 is less than... the sheet's corners are far from
        // the neck, so the fillet: 200 − 10).
        let [x, y, w, h] = members[1].rect;
        assert_eq!((x, w), (320.0, 160.0));
        assert_eq!(y, 56.0 - 26.0);
        assert_eq!(y + h, 70.0 + 190.0);
        // Its ends rounded by as much as each reached, at most half its
        // width: 26 at the top, 80 at the bottom.
        assert_eq!(members[1].radii, [26.0, 26.0, 80.0, 80.0]);
        // The sheet is wider than the neck: unchanged, corners rounded.
        assert_eq!(members[2].rect, [220.0, 70.0, 360.0, 200.0]);
        assert_eq!(members[2].radii, [16.0; 4]);
        assert_eq!(members[2].bevel_radii, [16.0; 4]);
    }

    #[test]
    fn halves_join_both_ways_inside_each_other() {
        let members = group_members(
            &[
                member([0.0, 0.0, 160.0, 140.0], [24.0, 0.0, 0.0, 24.0], 0.0),
                member([160.0, 0.0, 160.0, 140.0], [0.0, 24.0, 24.0, 0.0], 0.0),
            ],
            14.0,
            1.0,
        );
        // Each reaches into the other up to the other's rounded corners.
        assert_eq!(members[0].rect, [0.0, 0.0, 296.0, 140.0]);
        assert_eq!(members[1].rect, [24.0, 0.0, 296.0, 140.0]);
        // Its own corners as they were; those it ends in inside the other
        // rounded by half its height (it reached 136).
        assert_eq!(members[0].radii, [24.0, 70.0, 70.0, 24.0]);
        assert_eq!(members[0].bevel_radii, [24.0, 70.0, 70.0, 24.0]);
    }

    /// A region with a mask (version 7) is drawn in its shape with the
    /// built-in material, its refraction no deeper than the shape at the
    /// surface's scale, never as a group's member nor with its shader;
    /// with a mask that is not usable, nothing.
    #[test]
    fn a_masked_region_is_its_mask_or_nothing() {
        let mut region =
            MaterialRegion::window_blur([10.0, 20.0, 100.0, 50.0], [8.0; 4], 0.0, [0.0; 4], 1.0);
        region.refraction = (30.0, 40.0);
        region.mask = Some(7);
        region.shader = Some(3);
        region.group = Some(1);
        let mapping = SurfaceMapping {
            dst: [0.0, 0.0, 400.0, 300.0],
            logical: [200.0, 150.0],
            opacity: 1.0,
            clip: None,
            bounds: None,
        };
        let programs = std::collections::HashMap::from([(
            3,
            ProgramInfo {
                outline: false,
                animated: false,
                pointer: false,
                fps: None,
                created: std::time::Duration::ZERO,
            },
        )]);
        let masks = std::collections::HashMap::from([(
            7,
            MaskInfo {
                width: 200,
                height: 100,
                depth: 6.5,
                softness: 3.0,
            },
        )]);
        let mut context = GlassContext::plain(false);
        context.programs = &programs;
        context.masks = &masks;
        let glass = glass_of(std::slice::from_ref(&region), &[], mapping, &context);
        assert_eq!(glass.len(), 1);
        let g = &glass[0];
        assert_eq!(g.rect, [20.0, 40.0, 200.0, 100.0]);
        assert_eq!(
            g.mask,
            Some(MaskDraw {
                id: 7,
                size: [200.0, 100.0],
                softness: 3.0,
            })
        );
        assert_eq!(g.radii, [0.0; 4]);
        assert!(g.custom.is_none() && g.members.is_empty());
        // A texel is a pixel of the output here: 6.5 px deep at most.
        assert_eq!((g.depth, g.band), (6.5, 6.5));

        let none = std::collections::HashMap::new();
        context.masks = &none;
        assert!(glass_of(&[region], &[], mapping, &context).is_empty());
    }

    #[test]
    fn a_flush_side_ends_its_reach_rounded_above_the_other_s_corner() {
        // An island (radius 12) and a neck as wide as its right part,
        // their right sides flush: the neck reaches up into the island
        // (24: its depth but for its far corner), rounded on the flush side
        // only as far as it reaches beyond the island's corner there (24 −
        // 12; a rounder corner and the island's own would both fall short
        // of the common side), on the other by half its width.
        let members = group_members(
            &[
                member([300.0, 40.0, 400.0, 36.0], [12.0; 4], 0.0),
                member([340.0, 76.0, 360.0, 14.0], [0.0; 4], 8.0),
            ],
            0.0,
            1.0,
        );
        let [_, y, _, h] = members[1].rect;
        assert_eq!((y, y + h), (52.0, 90.0));
        assert_eq!(members[1].radii, [19.0, 12.0, 0.0, 0.0]);
    }

    #[test]
    fn only_sides_that_lie_on_each_other_and_within_join() {
        // Side by side but offset: the right piece's left side reaches
        // past the left piece's right side, so neither joins the other.
        let shapes = [
            member([0.0, 0.0, 100.0, 50.0], [0.0; 4], 0.0),
            member([100.0, 20.0, 100.0, 50.0], [8.0; 4], 6.0),
        ];
        let members = group_members(&shapes, 8.0, 1.0);
        assert_eq!(members[0].rect, shapes[0].0.0);
        assert_eq!(members[1].rect, shapes[1].0.0);
        assert_eq!(members[1].radii, [8.0; 4]);
        // A gap of more than 1/256 px: not joined either.
        let shapes = [
            member([0.0, 0.0, 100.0, 50.0], [0.0; 4], 0.0),
            member([20.0, 50.01, 60.0, 50.0], [0.0; 4], 6.0),
        ];
        let members = group_members(&shapes, 8.0, 1.0);
        let r = members[1].rect;
        assert!(r[1] == 50.01 && (r[3] - 50.0).abs() < 1e-4, "{r:?}");
        // Within it: joined, reaching up through the 50 px piece but for
        // the fillet (6).
        let shapes = [
            member([0.0, 0.0, 100.0, 50.0], [0.0; 4], 0.0),
            member([20.0, 50.001, 60.0, 50.0], [4.0; 4], 6.0),
        ];
        let members = group_members(&shapes, 8.0, 1.0);
        assert!(
            (members[1].rect[1] - 6.001).abs() < 1e-3,
            "{:?}",
            members[1].rect
        );
        assert_eq!(members[1].radii, [30.0, 30.0, 4.0, 4.0]);
    }

    #[test]
    fn the_default_tone_is_exactly_neutral() {
        assert_eq!(tone((1.0, 0.0), (0.0, 1.0)), NEUTRAL_TONE);
        // Saturation is clamped to its limit, the floor to the ceiling.
        let t = tone((3.0, 0.5), (0.5, 0.25));
        assert_eq!(t, [2.0, 0.5, 0.25, 0.25]);
        assert_eq!(tone((1.0, 0.0), (0.0, 0.0))[3], 0.0);
    }

    #[test]
    fn frost_and_refraction_raise_the_ladder() {
        let plain = region(0.0, 0.0, 100.0, 100.0, 8.0);
        let mut frosted = plain.clone();
        frosted.frost = 1.0;
        assert!(frosted.top_step() > plain.top_step());
        let mut lens = region(0.0, 0.0, 100.0, 100.0, 0.0);
        assert_eq!(lens.top_step(), 0);
        // A lens whose bevel does not fold reads the sharp copy only.
        lens.depth = 12.0;
        lens.band = 24.0;
        assert_eq!(lens.steps(), 1);
        // One that folds (deeper than its band) is blurred where it does.
        lens.depth = 60.0;
        assert!(lens.top_step() > 0);
        assert_eq!(lens.steps().count_ones(), lens.top_step() + 1);
    }
}
