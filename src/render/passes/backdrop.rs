//! The backdrop: a blurred copy of what is behind the glass, made once per
//! capture and shared by every region that samples it.
//!
//! # Method: a Gaussian ladder on two mip chains
//!
//! A *capture* copies the working image (everything drawn so far, in linear
//! light) into `base` and builds a ladder of blurred images from it. Ladder
//! step `k` holds the image blurred with a Gaussian of standard deviation
//! `σ_k = √2^k` output pixels: 1.41, 2, 2.83, 4, ... 128. Half-octave steps
//! go to two mip chains:
//!
//! - chain A, mip `j`: `σ = 1.41 · 2^j`, at `1/2^j` resolution;
//! - chain B, mip `j`: `σ = 2 · 2^j`, at the same resolution.
//!
//! Every step is stored at a resolution where its σ is 1.3 to 1.9 texels,
//! which keeps it band-limited (the Gaussian's response at the Nyquist
//! frequency is below 3·10⁻⁴), so a coarse level shows no aliasing and does
//! not shimmer when the content under it moves by a pixel. Each step is made
//! from the one below by a separable Gaussian whose variance is the
//! difference (Gaussians compose by adding variances), with halving folded
//! into the passes that go down an octave:
//!
//! - `A0 = G(1.29) * base`;
//! - `A(j+1) = halve(G(√5 texels of level j) * A(j))`;
//! - `B(j) = G(√2 texels) * A(j)`;
//! - when nothing reads A0 or B0 (any blur from 2.83 px up), A1 is made
//!   straight from the base, `A1 = halve(G(2.58) * base)`, which saves the
//!   two full-resolution passes of A0.
//!
//! The stored σ are slightly below the step's σ (1.29 instead of 1.41 and
//! 1.91 instead of 2 texels) because the material pass reads the levels with
//! a cubic B-spline (four bilinear fetches), which adds a variance of 1/3
//! texel²: what a region sees has exactly the step's σ, smoothly (C²)
//! interpolated, with no blockiness when a coarse level is magnified.
//!
//! A region asks for any σ; the material pass mixes the two neighbouring
//! steps with the weight that gives the requested *variance*. Two Gaussians
//! half an octave apart mix into a curve within a few per cent of a true
//! Gaussian, so every region gets its own blur strength for the price of
//! eight texture fetches, while the ladder is built once.
//!
//! Why not dual Kawase: it is cheaper, but its strength comes in discrete
//! iteration counts with an empirical mapping to σ and its kernel is not
//! Gaussian; the requirement here is the requested σ, per region.
//!
//! # Cost
//!
//! A capture only computes the steps up to the largest σ its regions need
//! (with frost and refraction included), and only inside a scissor
//! rectangle: the union of its regions' footprints grown by the reach of
//! every pass. At full resolution the ladder costs four single-axis passes
//! of 7 taps (A0 and B0); everything below runs at a quarter of the pixels
//! per octave, so a full-screen ladder is about six full-resolution passes.
//!
//! The textures are padded to a multiple of 64 pixels, so that every mip of
//! the chains has exactly half the size of the one above and one normalized
//! coordinate addresses the same point on every level. Past the output's
//! edge, the content is mirrored.

use std::f32::consts::SQRT_2;

use bytemuck::{Pod, Zeroable};

use crate::render::{WORKING_FORMAT, damage::Rect, profile::FrameStats};

/// Mips in each chain: σ up to 128 output pixels.
pub const LEVELS: u32 = 7;
/// The highest ladder step.
pub const LADDER_TOP: u32 = 2 * LEVELS;
/// The largest blur the ladder serves, in output pixels.
pub const MAX_SIGMA: f32 = 128.0;
/// The pyramid textures' sizes are multiples of this.
const PAD: u32 = 1 << (LEVELS - 1);

/// σ stored in chain A, in texels of its level: √(2 − 1/3).
const STORED_A: f32 = 1.290_994_4;
/// Added from A(j) to A(j+1), in texels of level j: √(4·5/3 − 5/3).
const STEP_DOWN: f32 = 2.236_068;
/// Added from A(j) to B(j), in texels of level j: √(11/3 − 5/3).
const STEP_ACROSS: f32 = SQRT_2;
/// A1 straight from the base, in texels of level 0: 2 · STORED_A.
const BASE_TO_A1: f32 = 2.581_989;
/// Kernels reach this many standard deviations.
const KERNEL_REACH: f32 = 3.5;
const MAX_TAPS: usize = 16;

/// The σ of ladder step `k`, in output pixels; step 0 is the sharp copy.
pub fn ladder_sigma(k: u32) -> f32 {
    if k == 0 { 0.0 } else { SQRT_2.powi(k as i32) }
}

/// The lowest ladder step at or above `sigma` (output pixels).
pub fn ladder_step_for(sigma: f32) -> u32 {
    if sigma <= 0.0 {
        return 0;
    }
    let k = (2.0 * sigma.log2() - 1e-4).ceil();
    (k.max(1.0) as u32).min(LADDER_TOP)
}

/// The highest ladder step at or below `sigma` (output pixels).
fn ladder_step_below(sigma: f32) -> u32 {
    if sigma < SQRT_2 {
        return 0;
    }
    ((2.0 * sigma.log2() + 1e-4).floor().max(0.0) as u32).min(LADDER_TOP)
}

/// The ladder steps (as a bit mask, bit k for step k) that a blur anywhere
/// from `low` to `high` output pixels reads: the steps bracketing every σ
/// in between.
pub fn ladder_steps_between(low: f32, high: f32) -> u32 {
    let (from, to) = (ladder_step_below(low), ladder_step_for(high.max(low)));
    (from..=to).fold(0, |mask, k| mask | (1 << k))
}

/// The highest step in a mask of ladder steps.
pub fn highest_step(steps: u32) -> u32 {
    31 - steps.max(1).leading_zeros()
}

/// One bilinear tap: offset from the output texel's centre (input texels)
/// and weight.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tap {
    pub offset: f32,
    pub weight: f32,
}

/// A normalized Gaussian of `sigma` input texels as bilinear taps. Without
/// `halving`, the output texel's centre is an input texel's centre; with
/// it, it lies between two input texels.
pub fn gaussian_taps(sigma: f32, halving: bool) -> Vec<Tap> {
    let radius = (sigma * KERNEL_REACH).ceil().max(1.0) as i32;
    let weight = |o: f32| (-o * o / (2.0 * sigma * sigma)).exp();
    let mut taps = Vec::new();
    let mut pair = |a: f32, b: f32| {
        let (wa, wb) = (weight(a), weight(b));
        let offset = (a * wa + b * wb) / (wa + wb);
        taps.push(Tap {
            offset,
            weight: wa + wb,
        });
        taps.push(Tap {
            offset: -offset,
            weight: wa + wb,
        });
    };
    if halving {
        // Texel centres at ±0.5, ±1.5, ...; pairs (0.5, 1.5), (2.5, 3.5), ...
        let mut i = 0;
        while i < radius {
            pair(i as f32 + 0.5, i as f32 + 1.5);
            i += 2;
        }
    } else {
        // The centre texel, then pairs (1, 2), (3, 4), ...
        let mut i = 1;
        while i <= radius {
            pair(i as f32, i as f32 + 1.0);
            i += 2;
        }
    }
    let mut all = Vec::with_capacity(taps.len() + 1);
    if !halving {
        all.push(Tap {
            offset: 0.0,
            weight: weight(0.0),
        });
    }
    all.extend(taps);
    let sum: f32 = all.iter().map(|t| t.weight).sum();
    for tap in &mut all {
        tap.weight /= sum;
    }
    assert!(
        all.len() <= MAX_TAPS,
        "kernel of σ {sigma} needs too many taps"
    );
    all
}

/// How far (in output pixels) a pass reads from the input around the output
/// texel, along its axis.
fn pass_reach(sigma: f32, input_texel: f32) -> f32 {
    ((sigma * KERNEL_REACH).ceil() + 1.5) * input_texel
}

/// What one step of the ladder needs to be computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// A(j)
    A(u32),
    /// A1, straight from the base (A0 is not computed).
    A1FromBase,
    /// B(j)
    B(u32),
}

/// What to compute for the ladder steps in `wanted` (a mask, bit k for
/// step k), in order: chain A down to the highest step (each A level is
/// made from the one above), and only the B levels that are wanted.
fn steps_for(wanted: u32) -> Vec<Step> {
    let top = highest_step(wanted);
    // Steps 1 (A0) and 2 (B0) are the full-resolution ones.
    let skip_a0 = wanted & 0b110 == 0 && top >= 3;
    let mut steps = Vec::new();
    for j in 0..LEVELS {
        if 2 * j < top {
            match j {
                0 if skip_a0 => {}
                1 if skip_a0 => steps.push(Step::A1FromBase),
                _ => steps.push(Step::A(j)),
            }
        }
        if wanted & (1 << (2 * j + 2)) != 0 {
            steps.push(Step::B(j));
        }
    }
    steps
}

/// How far (output pixels) each of a step's two passes reads along its
/// axis.
fn step_reach(step: Step) -> f32 {
    match step {
        Step::A(0) => pass_reach(STORED_A, 1.0),
        Step::A1FromBase => pass_reach(BASE_TO_A1, 1.0),
        Step::A(j) => pass_reach(STEP_DOWN, (1u32 << (j - 1)) as f32),
        Step::B(j) => pass_reach(STEP_ACROSS, (1u32 << j) as f32),
    }
}

/// How far a capture of the ladder steps in `wanted` reads around the area
/// its regions sample: the sum of the reach of every pass, plus the
/// B-spline's support on the top level.
pub fn capture_margin(wanted: u32) -> f32 {
    let top = highest_step(wanted);
    let mut margin = 2.0;
    for step in steps_for(wanted) {
        margin += step_reach(step);
    }
    if top > 0 {
        let j = (top - 1) / 2;
        margin += 2.0 * (1u32 << j) as f32;
    }
    margin
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct BlurParams {
    in_valid: [f32; 2],
    in_texture: [f32; 2],
    axis: [f32; 2],
    mode: [f32; 2],
    taps: [[f32; 4]; MAX_TAPS],
}

/// Pipelines and layouts; one per renderer.
#[derive(Debug)]
pub struct BackdropPass {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

/// Where a pass writes.
#[derive(Debug, Clone, Copy)]
enum Target {
    Scratch,
    A(u32),
    B(u32),
}

#[derive(Debug)]
struct Pass {
    bind_group: wgpu::BindGroup,
    offset: u32,
    target: Target,
    /// Viewport size in texels.
    size: (u32, u32),
    /// Output pixels per texel of the target, along x and y.
    texel: (u32, u32),
}

/// The ladder textures of one output, and the passes that fill them.
///
/// A *fine* pyramid has the chains' full-resolution levels (A0, B0, the
/// steps of σ 1.41 and 2) and a full-size scratch image. Without them (the
/// usual case: any blur from 2.83 px up reads none of them) the chains
/// start at level 1 and the scratch image is half as wide: about half the
/// memory (36 instead of 78 MB at 1920x1080). Every level that exists is
/// computed and read exactly as in a fine pyramid (the same sizes; texture
/// coordinates differ by powers of two only), so the picture is the same.
#[derive(Debug)]
pub struct Pyramid {
    /// The output's size.
    pub size: (u32, u32),
    /// The chains' level-0 size: `size` rounded up to a multiple of 64.
    pub padded: (u32, u32),
    /// Whether the chains have level 0 (see above).
    pub fine: bool,
    base: wgpu::Texture,
    pub base_view: wgpu::TextureView,
    _scratch: wgpu::Texture,
    scratch_view: wgpu::TextureView,
    _a: wgpu::Texture,
    _b: wgpu::Texture,
    /// All mips, for sampling: mip 0 is level [`Self::first_level`].
    pub a_view: wgpu::TextureView,
    pub b_view: wgpu::TextureView,
    /// Each level's view, by level (`None` below the first).
    a_mips: Vec<Option<wgpu::TextureView>>,
    b_mips: Vec<Option<wgpu::TextureView>>,
    _params: wgpu::Buffer,
    /// Horizontal and vertical pass of each step, by level (`None` where
    /// the pyramid cannot make it: A0, B0 and A1 from A0 without level 0).
    a_passes: Vec<Option<[Pass; 2]>>,
    b_passes: Vec<Option<[Pass; 2]>>,
    a1_from_base: [Pass; 2],
}

impl Pyramid {
    /// The chains' first level: 0 in a fine pyramid, else 1.
    pub fn first_level(&self) -> u32 {
        u32::from(!self.fine)
    }

    fn pass(&self, step: Step) -> &[Pass; 2] {
        let pass = match step {
            Step::A(j) => self.a_passes[j as usize].as_ref(),
            Step::A1FromBase => Some(&self.a1_from_base),
            Step::B(j) => self.b_passes[j as usize].as_ref(),
        };
        pass.expect("a pyramid without level 0 is only used for blurs that do not read it")
    }
}

/// Whether captures of the ladder steps `steps` read the full-resolution
/// levels (steps 1 and 2: σ below 2.83 output pixels), which only a fine
/// [`Pyramid`] has.
pub fn needs_fine(steps: u32) -> bool {
    steps & 0b110 != 0
}

/// A capture: what is copied and blurred, in output pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Capture {
    /// x0, y0, x1, y1: the union of the areas its regions sample.
    pub area: [f32; 4],
    /// The ladder steps its regions sample, bit k for step k.
    pub steps: u32,
}

impl Capture {
    /// The highest ladder step it computes.
    pub fn top(&self) -> u32 {
        highest_step(self.steps)
    }

    /// What the capture copies out of the working image (of `size`): its
    /// area grown by [`capture_margin`], in whole pixels, inside the
    /// image. Every pixel there must hold what is behind its glass.
    pub fn copy_rect(&self, size: (u32, u32)) -> Rect {
        let margin = capture_margin(self.steps);
        let [x0, y0, x1, y1] = self.area;
        let grown = Rect::around_bounds([x0 - margin, y0 - margin, x1 + margin, y1 + margin]);
        grown.intersect(&Rect::of_size(size)).unwrap_or_default()
    }
}

impl BackdropPass {
    pub fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("../shaders/blur.wgsl"));
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("backdrop pass"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(
                            std::mem::size_of::<BlurParams>() as u64
                        ),
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("backdrop pass"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("backdrop pass"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: WORKING_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("backdrop pass"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        Self {
            pipeline,
            layout,
            sampler,
        }
    }

    /// Creates the ladder textures for an output of `size` pixels, with the
    /// full-resolution levels if `fine` (see [`Pyramid`]).
    pub fn pyramid(
        &self,
        device: &wgpu::Device,
        owner: &str,
        size: (u32, u32),
        fine: bool,
    ) -> Pyramid {
        let padded = (size.0.div_ceil(PAD) * PAD, size.1.div_ceil(PAD) * PAD);
        let first = u32::from(!fine);
        // Without level 0 nothing writes the scratch image wider than half
        // the padded width (A1 from the base: half wide, full height).
        let scratch_size = (padded.0 >> first, padded.1);
        let chain_size = (padded.0 >> first, padded.1 >> first);
        let texture = |what: &str, size: (u32, u32), mips: u32, usage: wgpu::TextureUsages| {
            crate::render::accounting::texture(
                device,
                crate::render::accounting::Kind::Output,
                owner,
                what,
                &wgpu::TextureDescriptor {
                    label: None,
                    size: wgpu::Extent3d {
                        width: size.0,
                        height: size.1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: mips,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: WORKING_FORMAT,
                    usage,
                    view_formats: &[],
                },
            )
        };
        let sampled_target =
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        let base = texture(
            "backdrop base",
            size,
            1,
            wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let scratch = texture("backdrop scratch", scratch_size, 1, sampled_target);
        let a = texture(
            "backdrop chain A",
            chain_size,
            LEVELS - first,
            sampled_target,
        );
        let b = texture(
            "backdrop chain B",
            chain_size,
            LEVELS - first,
            sampled_target,
        );
        // The view of level j (mip j - first).
        let mip_view = |t: &wgpu::Texture, j: u32| {
            (j >= first).then(|| {
                t.create_view(&wgpu::TextureViewDescriptor {
                    base_mip_level: j - first,
                    mip_level_count: Some(1),
                    ..Default::default()
                })
            })
        };
        let base_view = base.create_view(&Default::default());
        let scratch_view = scratch.create_view(&Default::default());
        let a_view = a.create_view(&Default::default());
        let b_view = b.create_view(&Default::default());
        let a_mips: Vec<_> = (0..LEVELS).map(|j| mip_view(&a, j)).collect();
        let b_mips: Vec<_> = (0..LEVELS).map(|j| mip_view(&b, j)).collect();

        let alignment = device.limits().min_uniform_buffer_offset_alignment as usize;
        let stride = std::mem::size_of::<BlurParams>().div_ceil(alignment) * alignment;
        let level = |j: u32| (padded.0 >> j, padded.1 >> j);
        let fsize = |s: (u32, u32)| [s.0 as f32, s.1 as f32];

        // Every pass, described before the GPU objects are made.
        struct Spec<'a> {
            input: &'a wgpu::TextureView,
            in_valid: (u32, u32),
            in_texture: (u32, u32),
            horizontal: bool,
            halving: bool,
            sigma: f32,
            target: Target,
            size: (u32, u32),
            texel: (u32, u32),
        }
        let mut a_specs: Vec<Option<[Spec<'_>; 2]>> = Vec::new();
        let mut b_specs: Vec<Option<[Spec<'_>; 2]>> = Vec::new();
        for j in 0..LEVELS {
            let lj = level(j);
            let t = 1u32 << j;
            if j < first {
                a_specs.push(None);
                b_specs.push(None);
                continue;
            }
            if j == first && first > 0 {
                // A1 is made from the base alone (`a1_from_base`).
                a_specs.push(None);
            } else if j == 0 {
                a_specs.push(Some([
                    Spec {
                        input: &base_view,
                        in_valid: size,
                        in_texture: size,
                        horizontal: true,
                        halving: false,
                        sigma: STORED_A,
                        target: Target::Scratch,
                        size: (padded.0, size.1),
                        texel: (1, 1),
                    },
                    Spec {
                        input: &scratch_view,
                        in_valid: (padded.0, size.1),
                        in_texture: scratch_size,
                        horizontal: false,
                        halving: false,
                        sigma: STORED_A,
                        target: Target::A(0),
                        size: padded,
                        texel: (1, 1),
                    },
                ]));
            } else {
                let above = level(j - 1);
                a_specs.push(Some([
                    Spec {
                        input: a_mips[j as usize - 1]
                            .as_ref()
                            .expect("the level above exists"),
                        in_valid: above,
                        in_texture: above,
                        horizontal: true,
                        halving: true,
                        sigma: STEP_DOWN,
                        target: Target::Scratch,
                        size: (lj.0, above.1),
                        texel: (t, t / 2),
                    },
                    Spec {
                        input: &scratch_view,
                        in_valid: (lj.0, above.1),
                        in_texture: scratch_size,
                        horizontal: false,
                        halving: true,
                        sigma: STEP_DOWN,
                        target: Target::A(j),
                        size: lj,
                        texel: (t, t),
                    },
                ]));
            }
            b_specs.push(Some([
                Spec {
                    input: a_mips[j as usize].as_ref().expect("the level exists"),
                    in_valid: lj,
                    in_texture: lj,
                    horizontal: true,
                    halving: false,
                    sigma: STEP_ACROSS,
                    target: Target::Scratch,
                    size: lj,
                    texel: (t, t),
                },
                Spec {
                    input: &scratch_view,
                    in_valid: lj,
                    in_texture: scratch_size,
                    horizontal: false,
                    halving: false,
                    sigma: STEP_ACROSS,
                    target: Target::B(j),
                    size: lj,
                    texel: (t, t),
                },
            ]));
        }

        let level1 = level(1);
        let a1_spec = [
            Spec {
                input: &base_view,
                in_valid: size,
                in_texture: size,
                horizontal: true,
                halving: true,
                sigma: BASE_TO_A1,
                target: Target::Scratch,
                size: (level1.0, size.1),
                texel: (2, 1),
            },
            Spec {
                input: &scratch_view,
                in_valid: (level1.0, size.1),
                in_texture: scratch_size,
                horizontal: false,
                halving: true,
                sigma: BASE_TO_A1,
                target: Target::A(1),
                size: level1,
                texel: (2, 2),
            },
        ];

        // Parameters of every pass, at aligned offsets of one buffer.
        let all_specs: Vec<&Spec<'_>> = a_specs
            .iter()
            .chain(&b_specs)
            .flatten()
            .chain(std::iter::once(&a1_spec))
            .flatten()
            .collect();
        let mut bytes = vec![0u8; stride * all_specs.len()];
        for (slot, spec) in all_specs.iter().enumerate() {
            let taps = gaussian_taps(spec.sigma, spec.halving);
            let mut params = BlurParams {
                in_valid: fsize(spec.in_valid),
                in_texture: fsize(spec.in_texture),
                axis: if spec.horizontal {
                    [1.0, 0.0]
                } else {
                    [0.0, 1.0]
                },
                mode: [if spec.halving { 1.0 } else { 0.0 }, taps.len() as f32],
                taps: [[0.0; 4]; MAX_TAPS],
            };
            for (out, tap) in params.taps.iter_mut().zip(&taps) {
                *out = [tap.offset, tap.weight, 0.0, 0.0];
            }
            let offset = slot * stride;
            bytes[offset..offset + std::mem::size_of::<BlurParams>()]
                .copy_from_slice(bytemuck::bytes_of(&params));
        }
        let params = crate::render::accounting::buffer(
            device,
            crate::render::accounting::Kind::Output,
            owner,
            "backdrop pass parameters",
            &wgpu::BufferDescriptor {
                label: None,
                size: bytes.len() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: true,
            },
        );
        params
            .slice(..)
            .get_mapped_range_mut()
            .expect("the buffer is mapped at creation")
            .copy_from_slice(&bytes);
        params.unmap();

        let mut slot = 0usize;
        let mut build = |spec: &Spec<'_>| -> Pass {
            let offset = (slot * stride) as u32;
            slot += 1;
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("backdrop pass"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(spec.input),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &params,
                            offset: 0,
                            size: wgpu::BufferSize::new(std::mem::size_of::<BlurParams>() as u64),
                        }),
                    },
                ],
            });
            Pass {
                bind_group,
                offset,
                target: spec.target,
                size: spec.size,
                texel: spec.texel,
            }
        };
        // Same order as `all_specs`, so the offsets match.
        let a_passes: Vec<Option<[Pass; 2]>> = a_specs
            .iter()
            .map(|s| s.as_ref().map(|[h, v]| [build(h), build(v)]))
            .collect();
        let b_passes: Vec<Option<[Pass; 2]>> = b_specs
            .iter()
            .map(|s| s.as_ref().map(|[h, v]| [build(h), build(v)]))
            .collect();
        let a1_from_base = [build(&a1_spec[0]), build(&a1_spec[1])];
        drop(a_specs);
        drop(b_specs);

        Pyramid {
            size,
            padded,
            fine,
            base,
            base_view,
            _scratch: scratch,
            scratch_view,
            _a: a,
            _b: b,
            a_view,
            b_view,
            a_mips,
            b_mips,
            _params: params,
            a_passes,
            b_passes,
            a1_from_base,
        }
    }

    /// Records one capture: copies the working image into the base and
    /// computes the ladder steps `capture.steps`, inside the capture's area
    /// grown by [`capture_margin`]. Returns the number of blur passes.
    pub fn encode_capture(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pyramid: &Pyramid,
        working: &wgpu::Texture,
        capture: &Capture,
        stats: &mut FrameStats,
    ) -> u32 {
        let margin = capture_margin(capture.steps);
        let [x0, y0, x1, y1] = capture.area;
        let grown = [x0 - margin, y0 - margin, x1 + margin, y1 + margin];

        // The base: only the part of the output inside the grown area.
        let Some(copy) = super::checked(&capture.copy_rect(pyramid.size), pyramid.size) else {
            return 0;
        };
        let (bx0, by0, bx1, by1) = (
            copy.x0 as u32,
            copy.y0 as u32,
            copy.x1 as u32,
            copy.y1 as u32,
        );
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: working,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: bx0,
                    y: by0,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &pyramid.base,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: bx0,
                    y: by0,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: bx1 - bx0,
                height: by1 - by0,
                depth_or_array_layers: 1,
            },
        );
        stats.pass();
        stats.pixels += u64::from(bx1 - bx0) * u64::from(by1 - by0);

        let mut passes = 0;
        for step in steps_for(capture.steps) {
            for pass in pyramid.pass(step) {
                if self.encode_pass(encoder, pyramid, pass, &[grown], stats) {
                    passes += 1;
                }
            }
        }
        passes
    }

    /// Records an update of the capture the pyramid holds, where only the
    /// rectangles `changed` (inside its copy area) differ in what is behind
    /// the glass: they are copied into the base again, and each ladder step
    /// is computed again where it can differ (the changed area grown by the
    /// reach of the passes so far), its first pass also above and below
    /// that by the second pass's reach, so that the second reads only what
    /// the first computed now. Everywhere the full capture is exact, the
    /// update gives the same values. Returns the number of blur passes.
    pub fn encode_capture_update(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pyramid: &Pyramid,
        working: &wgpu::Texture,
        capture: &Capture,
        changed: &[Rect],
        stats: &mut FrameStats,
    ) -> u32 {
        let copy = capture.copy_rect(pyramid.size);
        let margin = capture_margin(capture.steps);
        let [x0, y0, x1, y1] = capture.area;
        let grown = [x0 - margin, y0 - margin, x1 + margin, y1 + margin];
        let changed: Vec<Rect> = changed
            .iter()
            .filter_map(|r| r.intersect(&copy))
            .filter_map(|r| super::checked(&r, pyramid.size))
            .collect();
        for r in &changed {
            let origin = wgpu::Origin3d {
                x: r.x0 as u32,
                y: r.y0 as u32,
                z: 0,
            };
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: working,
                    mip_level: 0,
                    origin,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &pyramid.base,
                    mip_level: 0,
                    origin,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: r.width(),
                    height: r.height(),
                    depth_or_array_layers: 1,
                },
            );
            stats.pass();
            stats.pixels += r.area();
        }
        let clip = |b: [f32; 4]| -> Option<[f32; 4]> {
            let r = [
                b[0].max(grown[0]),
                b[1].max(grown[1]),
                b[2].min(grown[2]),
                b[3].min(grown[3]),
            ];
            (r[0] < r[2] && r[1] < r[3]).then_some(r)
        };
        let mut passes = 0;
        let mut reach = 0.0;
        for step in steps_for(capture.steps) {
            let pass_reach = step_reach(step);
            reach += pass_reach;
            let second: Vec<[f32; 4]> = changed
                .iter()
                .filter_map(|r| {
                    let b = r.bounds();
                    clip([b[0] - reach, b[1] - reach, b[2] + reach, b[3] + reach])
                })
                .collect();
            let first: Vec<[f32; 4]> = second
                .iter()
                .filter_map(|b| clip([b[0], b[1] - pass_reach, b[2], b[3] + pass_reach]))
                .collect();
            let [h, v] = pyramid.pass(step);
            if self.encode_pass(encoder, pyramid, h, &first, stats) {
                passes += 1;
            }
            if self.encode_pass(encoder, pyramid, v, &second, stats) {
                passes += 1;
            }
        }
        passes
    }

    /// Records `pass` inside each of `areas` (output pixels); false if
    /// they are all empty.
    fn encode_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pyramid: &Pyramid,
        pass: &Pass,
        areas: &[[f32; 4]],
        stats: &mut FrameStats,
    ) -> bool {
        // The areas in the target's texels, rounded outwards.
        let (tx, ty) = (pass.texel.0 as f32, pass.texel.1 as f32);
        let scissors: Vec<(u32, u32, u32, u32)> = areas
            .iter()
            .filter_map(|area| {
                let x0 = ((area[0] / tx).floor().max(0.0) as u32).min(pass.size.0);
                let y0 = ((area[1] / ty).floor().max(0.0) as u32).min(pass.size.1);
                let x1 = ((area[2] / tx).ceil().max(0.0) as u32).min(pass.size.0);
                let y1 = ((area[3] / ty).ceil().max(0.0) as u32).min(pass.size.1);
                (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
            })
            .collect();
        if scissors.is_empty() {
            return false;
        }
        fn level(mips: &[Option<wgpu::TextureView>], j: u32) -> &wgpu::TextureView {
            mips[j as usize]
                .as_ref()
                .expect("passes only write levels the pyramid has")
        }
        let view = match pass.target {
            Target::Scratch => &pyramid.scratch_view,
            Target::A(j) => level(&pyramid.a_mips, j),
            Target::B(j) => level(&pyramid.b_mips, j),
        };
        let mut render = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("backdrop pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        render.set_pipeline(&self.pipeline);
        render.set_viewport(0.0, 0.0, pass.size.0 as f32, pass.size.1 as f32, 0.0, 1.0);
        render.set_bind_group(0, &pass.bind_group, &[pass.offset]);
        stats.pass();
        for (x0, y0, x1, y1) in scissors {
            let r = Rect::new(x0 as i32, y0 as i32, x1 as i32, y1 as i32);
            if !super::set_scissor(&mut render, &r, pass.size) {
                continue;
            }
            render.draw(0..3, 0..1);
            stats.draw(u64::from(x1 - x0) * u64::from(y1 - y0));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Variance of a kernel given as bilinear taps, in input texels², by
    /// expanding each tap back into its two texels.
    fn variance(taps: &[Tap], halving: bool) -> f32 {
        let grid = if halving { 0.5 } else { 0.0 };
        taps.iter()
            .map(|t| {
                // A tap at fraction f between texels a and a+1 stands for
                // weights (1-f, f) on them: its variance is o² + f(1-f).
                let f = (t.offset.abs() - grid).fract();
                t.weight * (t.offset * t.offset + f * (1.0 - f))
            })
            .sum()
    }

    #[test]
    fn taps_are_normalized_and_have_the_right_variance() {
        for (sigma, halving) in [(STORED_A, false), (STEP_ACROSS, false), (STEP_DOWN, true)] {
            let taps = gaussian_taps(sigma, halving);
            let sum: f32 = taps.iter().map(|t| t.weight).sum();
            assert!((sum - 1.0).abs() < 1e-5);
            let v = variance(&taps, halving);
            assert!(
                (v - sigma * sigma).abs() < 0.03 * sigma * sigma,
                "σ {sigma}: variance {v}, expected {}",
                sigma * sigma
            );
        }
    }

    #[test]
    fn ladder_steps_cover_the_requested_blur() {
        assert_eq!(ladder_step_for(0.0), 0);
        assert_eq!(ladder_step_for(0.5), 1);
        assert_eq!(ladder_step_for(SQRT_2), 1);
        assert_eq!(ladder_step_for(2.0), 2);
        assert_eq!(ladder_step_for(2.1), 3);
        assert_eq!(ladder_step_for(128.0), LADDER_TOP);
        assert_eq!(ladder_step_for(1000.0), LADDER_TOP);
        for k in 1..=LADDER_TOP {
            assert!(ladder_sigma(k) >= ladder_sigma(k - 1));
        }
        assert!((ladder_sigma(LADDER_TOP) - MAX_SIGMA).abs() < 1e-3);
    }

    #[test]
    fn a1_from_the_base_equals_a1_from_a0() {
        // Both are the base blurred by 2 · STORED_A at level 0.
        let via_a0 = (STORED_A.powi(2) + STEP_DOWN.powi(2)).sqrt();
        assert!((via_a0 - BASE_TO_A1).abs() < 1e-4);
        assert!(gaussian_taps(BASE_TO_A1, true).len() <= MAX_TAPS);
    }

    #[test]
    fn the_chain_composes_to_the_step_sigmas() {
        // A(j) stored σ in output pixels, built by adding variances.
        let mut a = STORED_A;
        for j in 0..LEVELS - 1 {
            let texel = (1u32 << j) as f32;
            let b = (a * a + (STEP_ACROSS * texel).powi(2)).sqrt();
            // What the material pass sees: plus the B-spline's 1/3 texel².
            let seen_a = (a * a + texel * texel / 3.0).sqrt();
            let seen_b = (b * b + texel * texel / 3.0).sqrt();
            assert!((seen_a - ladder_sigma(2 * j + 1)).abs() < 1e-3, "A{j}");
            assert!((seen_b - ladder_sigma(2 * j + 2)).abs() < 1e-3, "B{j}");
            a = (a * a + (STEP_DOWN * texel).powi(2)).sqrt();
        }
    }

    #[test]
    fn margin_grows_with_the_top_step() {
        let upto = |k: u32| (1u32 << (k + 1)) - 1;
        assert!(capture_margin(upto(1)) < capture_margin(upto(5)));
        assert!(capture_margin(upto(5)) < capture_margin(upto(LADDER_TOP)));
        // At least three standard deviations of the top step.
        for k in 1..=LADDER_TOP {
            assert!(capture_margin(1 << k) >= 3.0 * ladder_sigma(k), "step {k}");
        }
    }

    #[test]
    fn only_the_wanted_steps_are_computed() {
        // σ 22: between steps 8 (B3) and 9 (A4). Chain A down to A4, and
        // B3 only.
        let wanted = ladder_steps_between(22.0, 22.0);
        assert_eq!(wanted, (1 << 8) | (1 << 9));
        assert_eq!(
            steps_for(wanted),
            [
                Step::A1FromBase,
                Step::A(2),
                Step::A(3),
                Step::B(3),
                Step::A(4)
            ]
        );
        // Small blurs read A0 or B0, so A0 is computed.
        assert_eq!(steps_for(0b1100), [Step::A(0), Step::B(0), Step::A(1)]);
        // A range of σ wants every step in between.
        assert_eq!(
            ladder_steps_between(2.0, 4.0),
            (1 << 2) | (1 << 3) | (1 << 4)
        );
        // On a step exactly: that step alone.
        assert_eq!(ladder_steps_between(4.0, 4.0), 1 << 4);
        // Below the first step: the sharp copy and step 1.
        assert_eq!(ladder_steps_between(0.0, 1.0), 0b11);
        assert_eq!(ladder_steps_between(0.0, 0.0), 1);
        assert_eq!(highest_step(1), 0);
        assert_eq!(highest_step(0b1010), 3);
    }
}
