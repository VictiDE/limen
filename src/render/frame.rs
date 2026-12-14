//! Builds and submits one frame for one output.

use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::Instant,
};

use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    reexports::wayland_server::{Resource, backend::ObjectId},
    wayland::compositor::with_states,
};

use super::{
    RenderTarget, Renderer, WORKING_FORMAT,
    color::LinearRgba,
    damage::{
        Damage, DamageTracker, DrawnSurface, FrameDescription, Rect, Region, SurfaceKey,
        buffer_damage_to_frame,
    },
    dmabuf::{DmabufTexture, Ownership},
    effects::{
        EffectDraw, EffectEncode, EffectLayers, EffectUniform, FrameEffect, FrozenDraw,
        LayerTarget, MAX_EFFECTS_PER_FRAME,
    },
    errors,
    import::{ImportError, ImportedFrom, Importer, SurfaceTextureSlot},
    memory::ImportShort,
    passes::{
        compose::{Quad, QuadClip, QuadFx, UvMap},
        material::{self, Cover, GlassOutputState, Repaint, Repainting, SurfaceMapping, Working},
        present::{PresentCursor, PresentParams},
    },
};
use crate::scene::{
    SceneSurface,
    fx::{LocalShadow, LocalShape, SurfaceFx},
};

/// The buffer contents last refused by the import (`ImportedFrom`), in the
/// surface's data map: drawn as nothing, not tried again until the client
/// commits something else.
type RefusedImport = std::sync::Mutex<Option<super::import::ImportedFrom>>;

/// Which part of the global logical space a frame shows, and how.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameView {
    /// The global logical point at the output's top-left corner.
    pub origin: [f64; 2],
    /// Output pixels per logical pixel.
    pub scale: f64,
    /// The output's transform: the frame is composed upright and turned
    /// into the mode's orientation by the present pass.
    pub transform: smithay::utils::Transform,
    /// Pixels composed beyond the output's edges (left, top, right,
    /// bottom), so that glass near a seam with another output sees what is
    /// behind it on the other side; zero where the output has no
    /// neighbour (there the backdrop is mirrored at the edge).
    pub pad: [u32; 4],
}

impl FrameView {
    /// A frame of `scale` whose origin is the global origin, upright, with
    /// no margin: a window drawn alone, a test's scene.
    pub fn plain(scale: f64) -> Self {
        Self {
            origin: [0.0, 0.0],
            scale,
            transform: smithay::utils::Transform::Normal,
            pad: [0; 4],
        }
    }

    /// The working image's size for an upright frame of `upright` pixels.
    fn working_size(&self, upright: (u32, u32)) -> (u32, u32) {
        (
            upright.0 + self.pad[0] + self.pad[2],
            upright.1 + self.pad[1] + self.pad[3],
        )
    }
}

/// How many frames of damage are kept for targets that are older than the
/// last frame (buffer age): the DRM backend's three scan-out images need
/// two.
const HISTORY: usize = 4;

/// What the renderer keeps per output between frames.
#[derive(Debug, Default)]
pub struct OutputRenderState {
    /// Whose images these are, for the GPU memory report
    /// (`render::accounting`): the output's name (set by the backend), or
    /// a window capture's.
    pub owner: String,
    working: Option<WorkingImage>,
    damage: DamageTracker,
    glass: GlassOutputState,
    /// What the last frames repainted, in the target's orientation, newest
    /// first: a target that holds an older frame gets these repainted too.
    /// One entry per frame of the output's swapchain.
    history: VecDeque<Region>,
    /// What frames drawn outside the swapchain repainted
    /// (`RenderTarget::chained`): the next frame of the swapchain repaints
    /// it too, and its history entry includes it.
    carry: Region,
    /// What the last rendered frame repainted, in the target's orientation.
    last_damage: Region,
    /// The repaint plan, kept so that its lists are not allocated anew
    /// every frame.
    repaint: Repaint,
    /// The cursor the last frame laid over the image (its contents and its
    /// rectangle in the working image): a cursor that moved or changed
    /// repaints where it was and is.
    cursor: Option<(ImportedFrom, [i32; 4])>,
    /// The reference render of the damage check (`render::verify`): its
    /// state and its target.
    shadow: Option<Box<OutputRenderState>>,
    shadow_target: Option<(wgpu::Texture, wgpu::TextureView)>,
    /// The offscreen pictures of window animations (`render::effects`):
    /// only while a frame of this output has one.
    effect_layers: Option<EffectLayers>,
    /// The last frame drew animations: the next one repaints in full.
    effect_frame: bool,
}

impl OutputRenderState {
    /// A new state whose images are reported as `owner`'s.
    pub fn owned_by(owner: String) -> Self {
        Self {
            owner,
            ..Self::default()
        }
    }

    /// Makes the next frame paint in full.
    pub fn reset_damage(&mut self) {
        self.damage.reset();
        self.cursor = None;
    }

    /// Makes the next frame paint in full and drops the glass backdrop
    /// images, which keep pixels of earlier frames outside the area a
    /// capture writes. They are made again (cleared) by the next capture.
    pub fn forget(&mut self) {
        self.damage.reset();
        self.cursor = None;
        self.glass = GlassOutputState::default();
        self.history.clear();
        self.carry.clear();
    }

    /// Lets go of what the output keeps only to make later frames cheaper:
    /// the glass pyramid (the next capture is taken in full), the animation
    /// layers and the damage check's reference, all made again by the
    /// frames that need them. For the card short of memory and
    /// `memory trim`.
    pub fn trim(&mut self) {
        self.glass.release();
        self.effect_layers = None;
        self.shadow = None;
        self.shadow_target = None;
    }

    /// Lets go of every image the output keeps between frames: for an
    /// output powered off, whose next frame is drawn in full anyway (the
    /// wake forgets the last). The working image, the glass pyramid, the
    /// animation layers and the damage check's reference go; screen
    /// captures of the output wait for its next frame, as they do while it
    /// draws none.
    pub fn release(&mut self) {
        self.trim();
        self.forget();
        self.working = None;
    }

    /// Whether it keeps a working image (tests).
    pub fn has_working_image(&self) -> bool {
        self.working.is_some()
    }

    /// The working image of the last rendered frame (linear light) and the
    /// present pass's bind group that reads the output's frame from it
    /// (turned by the output's transform): what screen capture converts
    /// into clients' buffers (`crate::capture`).
    pub fn last_frame(&self) -> Option<LastFrame<'_>> {
        self.working.as_ref().map(|w| LastFrame {
            size: w.params.target_size(),
            present_input: &w.present_input,
        })
    }

    /// What a screen colour sample reads (`protocol::screen_colour`): the
    /// working image of the last rendered frame, where the output's
    /// upright frame is in it, and the description of what that frame drew
    /// (none after a reset, until the next frame).
    pub fn sample_source(
        &self,
    ) -> Option<(super::passes::sample::Source<'_>, Option<&FrameDescription>)> {
        let w = self.working.as_ref()?;
        Some((
            super::passes::sample::Source {
                view: &w.view,
                working: w.size,
                offset: w.params.offset,
                size: w.params.size,
            },
            self.damage.last(),
        ))
    }

    /// Whether the last frame drawn showed `surface` (tests).
    pub fn shows(&self, surface: &ObjectId) -> bool {
        self.damage.last().is_some_and(|d| {
            d.surfaces
                .iter()
                .any(|s| matches!(&s.key, SurfaceKey::Surface(id, _) if id == surface))
        })
    }

    /// What the last rendered frame changed, in the frame's pixels in the
    /// mode's orientation (all of it for a frame painted in full): what
    /// captures and the nested host are told.
    pub fn last_damage(&self) -> &Region {
        &self.last_damage
    }

    /// Whether the output keeps a glass pyramid, and whether that has the
    /// full-resolution levels (tests).
    pub fn pyramid_kind(&self) -> Option<bool> {
        self.glass.pyramid_kind()
    }

    /// Whether this output keeps the offscreen pictures of window
    /// animations (only while it draws one).
    pub fn has_effect_layers(&self) -> bool {
        self.effect_layers.is_some()
    }
}

/// See [`OutputRenderState::last_frame`].
#[derive(Debug, Clone, Copy)]
pub struct LastFrame<'a> {
    /// The frame's size in the mode's orientation: what the present pass
    /// writes from it.
    pub size: (u32, u32),
    pub present_input: &'a wgpu::BindGroup,
}

#[derive(Debug)]
struct WorkingImage {
    size: (u32, u32),
    params: PresentParams,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    present_input: wgpu::BindGroup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    /// A frame was rendered and submitted to the target.
    Rendered,
    /// Nothing changed since the last frame; the target was not touched.
    Unchanged,
    /// The GPU rejected every attempt at the frame (`render::errors`):
    /// nothing was drawn, the target holds what it held, and the next frame
    /// paints in full. Not to be shown or counted as drawn.
    Failed,
}

/// How a frame is drawn again after the GPU rejected it (see
/// `docs/gpu-errors.md`): in full (a partial repaint's plan may have been
/// wrong); without the client surfaces that changed since the last frame
/// that was drawn; without any client surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Attempt {
    Normal,
    Full,
    WithoutChanged,
    WithoutClients,
}

/// The pieces of the renderer import needs, borrowed from it.
fn importer(renderer: &Renderer) -> Importer<'_> {
    Importer {
        gpu: &renderer.gpu,
        layout: &renderer.compose.texture_layout,
        sampler: &renderer.compose.sampler,
        dmabuf: renderer.dmabuf.as_ref(),
        retirement: &renderer.retirement,
        uploaded: &renderer.uploaded,
        scratch: &renderer.upload_scratch,
        quarantine: &renderer.quarantine,
        import_errors: &renderer.import_errors,
        invalid_draw: &renderer.invalid_draw,
        memory: &renderer.memory,
    }
}

/// One surface ready to draw.
struct Prepared {
    bind_group: wgpu::BindGroup,
    drawn: DrawnSurface,
    /// What its client damaged since this output last drew it, in working
    /// image pixels, when only its contents changed.
    content_damage: Option<Region>,
    /// Where it is fully opaque.
    cover: Cover,
    /// The client dmabuf it samples, which needs ownership barriers.
    dmabuf: Option<std::sync::Arc<DmabufTexture>>,
}

/// Renders `surfaces` (back to front) over `background` into `target`,
/// unless the frame would equal the last one. `view` says which part of
/// the global space the frame shows (origin, scale, transform, margins);
/// see [`render_frame_with_cursor`] for the cursor.
pub fn render_frame(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    target: RenderTarget<'_>,
    view: FrameView,
    background: LinearRgba,
    surfaces: &[SceneSurface],
) -> FrameOutcome {
    render(
        renderer,
        state,
        Some(target),
        target.size,
        view,
        background,
        surfaces,
        &[],
        &[],
        &[],
    )
}

/// [`render_frame`] with the cursor laid over everything (`crate::cursor`):
/// by the present pass, not composed into the working image, so that the
/// working image is the frame without it (what captures that do not paint
/// the cursor take). Only the first of `cursors` is drawn. `effects`: the
/// window animations drawn through shaders (`render::effects`). `over`:
/// snapshots drawn over every surface as they are (the lock's picture
/// fading out after an unlock, `scene::effects::Veil`).
#[allow(clippy::too_many_arguments)]
pub fn render_frame_with_cursor(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    target: RenderTarget<'_>,
    view: FrameView,
    background: LinearRgba,
    surfaces: &[SceneSurface],
    cursors: &[crate::cursor::CursorDraw],
    effects: &[FrameEffect],
    over: &[FrozenDraw],
) -> FrameOutcome {
    render(
        renderer,
        state,
        Some(target),
        target.size,
        view,
        background,
        surfaces,
        cursors,
        effects,
        over,
    )
}

/// Like [`render_frame`] without the present pass: composes `surfaces` into
/// the working image of `state` only, for an image that is not an output's
/// (a window captured alone, see `crate::capture`).
pub fn render_working(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    size: (u32, u32),
    scale: f64,
    background: LinearRgba,
    surfaces: &[SceneSurface],
) -> FrameOutcome {
    // A window alone has no pointer over it: material shaders that read it
    // see none (its place on the output means nothing here).
    let frame = renderer.material.frame;
    renderer.material.frame.pointer = None;
    let outcome = render(
        renderer,
        state,
        None,
        size,
        FrameView::plain(scale),
        background,
        surfaces,
        &[],
        &[],
        &[],
    );
    renderer.material.frame = frame;
    outcome
}

/// `target_size` is the frame's size in the mode's orientation.
///
/// Every attempt runs inside an error scope (`render::errors`). A frame the
/// GPU rejected was never drawn: whatever its encoding touched (the damage
/// tracker, the history of the target's images, the kept glass capture,
/// the dmabufs' first acquires) is forgotten, and it is drawn again, each
/// time with less ([`Attempt`]), so that one bad surface can never freeze
/// an output. Surfaces left out are not drawn until they commit again.
#[allow(clippy::too_many_arguments)]
fn render(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    target: Option<RenderTarget<'_>>,
    target_size: (u32, u32),
    view: FrameView,
    background: LinearRgba,
    surfaces: &[SceneSurface],
    cursors: &[crate::cursor::CursorDraw],
    effects: &[FrameEffect],
    over: &[FrozenDraw],
) -> FrameOutcome {
    let device = renderer.gpu.device.clone();
    // Window animations are drawn by the first attempt only: a frame the
    // GPU rejected is drawn again without them, and if that one is
    // accepted, their shaders are taken for the cause and switched off
    // (`EffectPass::rejected`).
    let mut with_effects = !effects.is_empty();
    // From the first failure: the client surfaces that changed since the
    // last frame drawn, and all of them, with their commits.
    let mut changed: Vec<crate::render::Quarantined> = Vec::new();
    let mut all: Vec<crate::render::Quarantined> = Vec::new();
    // The card had no memory for this frame: it is tried once more, lean
    // (`render::memory`), and never by leaving clients out.
    let mut short = false;
    let attempts = [
        Attempt::Normal,
        Attempt::Full,
        Attempt::WithoutChanged,
        Attempt::WithoutClients,
    ];
    let mut next = 0;
    while next < attempts.len() {
        let attempt = attempts[next];
        next += 1;
        let excluded: &[crate::render::Quarantined] = match attempt {
            Attempt::WithoutChanged => &changed,
            Attempt::WithoutClients => &all,
            _ => &[],
        };
        let lean = renderer.memory.lean();
        renderer.material.lean = lean;
        let scope = errors::Scope::push(&device);
        let these_effects = if with_effects { effects } else { &[] };
        let (outcome, first_acquires) = render_attempt(
            renderer,
            state,
            target,
            target_size,
            view,
            background,
            surfaces,
            cursors,
            excluded,
            these_effects,
            over,
        );
        let errors = scope.pop();
        let simulated = renderer.memory.take_simulated();
        // A capture image the card refused while encoding made the frame
        // lean on the way (`material::encode_layers`).
        let lean = renderer.material.lean;
        if errors.is_empty() && !simulated {
            if !with_effects && !effects.is_empty() && attempt == Attempt::Full {
                // Accepted once the animations were left out.
                for e in effects {
                    if let Some(id) = e.program {
                        // A window shader: switched off for good
                        // (`Limen::window_shaders_refused` says so).
                        renderer.effects.remove_window_program(id);
                        renderer.effects.window_refused.push(id);
                        continue;
                    }
                    if !renderer.effects.rejected[e.kind.index()] {
                        tracing::error!(
                            animation = e.kind.name(),
                            "the GPU rejected a frame with this window animation's shader; \
                             the built-in animation is used until the shader changes"
                        );
                    }
                    renderer.effects.rejected[e.kind.index()] = true;
                }
            }
            if attempt >= Attempt::WithoutChanged {
                tracing::error!(
                    left_out = excluded.len(),
                    "the GPU rejected the frame until surfaces were left out; they are not \
                     drawn until they commit again"
                );
                renderer
                    .quarantine
                    .lock()
                    .unwrap()
                    .extend(excluded.iter().cloned());
                let mut hook = renderer.invalid_draw.lock().unwrap();
                if let Some(crate::render::InvalidDraw::Draw(id)) = hook.as_ref()
                    && excluded.iter().any(|(e, _)| e == id)
                {
                    *hook = None;
                }
            }
            if outcome == FrameOutcome::Rendered {
                renderer.memory.frame_drawn(lean);
            }
            // (Not on a lost device: nothing it was given is done.)
            if outcome == FrameOutcome::Rendered
                && renderer.verify_damage
                && !renderer.reference
                && !renderer.gpu.is_lost()
            {
                check_against_full_repaint(
                    renderer,
                    state,
                    target,
                    target_size,
                    view,
                    background,
                    surfaces,
                    cursors,
                    these_effects,
                    over,
                );
            }
            return outcome;
        }
        // Not drawn: the barriers of the rejected submission never ran.
        for texture in first_acquires {
            texture.forget_acquire();
        }
        with_effects = false;
        renderer.gpu_errors.rejected_frames += 1;
        if simulated || crate::render::memory::out_of_memory(&errors) {
            // Not the clients' doing: none is left out. What the output
            // keeps for glass and its working image go (made again when
            // there is room), and the frame is tried once more, lean; then
            // the last frame stays on the screen and the next try waits
            // (`Limen::output_due`).
            for error in &errors {
                renderer.gpu_errors.total += 1;
                renderer
                    .gpu_errors
                    .note(format!("frame ({attempt:?} attempt): {error}"));
            }
            renderer
                .memory
                .refused(crate::render::memory::AllocClass::Frame, "a frame's images");
            state.forget();
            state.working = None;
            if short || renderer.reference {
                break;
            }
            short = true;
            // The same attempt again, lean now.
            next -= 1;
            continue;
        }
        renderer
            .gpu_errors
            .record(&format!("frame ({attempt:?} attempt)"), &errors);
        if attempt == Attempt::Normal {
            (changed, all) = client_surfaces_since_drawn(state);
        }
        state.forget();
        if renderer.reference {
            break;
        }
    }
    if short {
        tracing::debug!("the card had no memory for a frame; the last one stays on the screen");
    } else {
        tracing::error!("the GPU rejected every attempt at a frame; nothing was drawn");
    }
    FrameOutcome::Failed
}

/// After a failed frame: the client surfaces of it whose contents differ
/// from the last frame drawn (or that it did not show), and all of them.
fn client_surfaces_since_drawn(
    state: &OutputRenderState,
) -> (
    Vec<crate::render::Quarantined>,
    Vec<crate::render::Quarantined>,
) {
    let Some(failed) = state.damage.last() else {
        return (Vec::new(), Vec::new());
    };
    let drawn = state.damage.previous();
    let mut changed = Vec::new();
    let mut all = Vec::new();
    for s in &failed.surfaces {
        let SurfaceKey::Surface(id, _) = &s.key else {
            continue;
        };
        let entry = (id.clone(), s.contents.commit);
        let before = drawn.and_then(|d| d.surfaces.iter().find(|o| o.key == s.key));
        if before.is_none_or(|o| o.contents != s.contents) && !changed.contains(&entry) {
            changed.push(entry.clone());
        }
        if !all.contains(&entry) {
            all.push(entry);
        }
    }
    (changed, all)
}

/// One attempt at a frame, leaving out the surface commits in `excluded`.
/// Returns the outcome and the dmabufs whose first acquire it recorded.
#[allow(clippy::too_many_arguments)]
fn render_attempt(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    target: Option<RenderTarget<'_>>,
    target_size: (u32, u32),
    view: FrameView,
    background: LinearRgba,
    surfaces: &[SceneSurface],
    cursors: &[crate::cursor::CursorDraw],
    excluded: &[crate::render::Quarantined],
    effects: &[FrameEffect],
    over: &[FrozenDraw],
) -> (FrameOutcome, Vec<std::sync::Arc<DmabufTexture>>) {
    let importer = importer(renderer);
    let high_contrast = renderer.material.high_contrast;
    // The upright frame, and the working image around it.
    let upright = {
        let s = view.transform.transform_size(
            smithay::utils::Size::<u32, smithay::utils::Logical>::from(target_size),
        );
        (s.w, s.h)
    };
    let size = view.working_size(upright);
    let offset = [f64::from(view.pad[0]), f64::from(view.pad[1])];
    // What client shaders read (`limen_materials_v1` version 5): the
    // frame's time, and the pointer in this frame's pixels while it is on
    // the output.
    let frame = renderer.material.frame;
    let pointer = frame.pointer.and_then(|p| {
        let x = (p[0] - view.origin[0]) * view.scale + offset[0];
        let y = (p[1] - view.origin[1]) * view.scale + offset[1];
        let (x0, y0) = (offset[0], offset[1]);
        let (x1, y1) = (x0 + f64::from(upright.0), y0 + f64::from(upright.1));
        (x >= x0 && y >= y0 && x < x1 && y < y1).then_some([x as f32, y as f32])
    });
    let glass_context = material::GlassContext {
        high_contrast,
        programs: &renderer.material.program_info,
        dark: &renderer.material.dark,
        now: frame.now,
        pointer,
        reduced_motion: frame.reduced_motion,
        masks: &renderer.material.mask_info,
    };
    // What this output drew of each surface last time: the commit its
    // contents came from, for the client's damage since then.
    let last: HashMap<&SurfaceKey, &ImportedFrom> = state
        .damage
        .last()
        .map(|d| d.surfaces.iter().map(|s| (&s.key, &s.contents)).collect())
        .unwrap_or_default();
    let mut drawn_before: HashMap<ObjectId, u32> = HashMap::new();
    // Each quad's window animation and layer, if it is drawn into one.
    let effects = &effects[..effects.len().min(MAX_EFFECTS_PER_FRAME)];
    let mut layer_of: Vec<Option<(usize, LayerTarget)>> = Vec::with_capacity(surfaces.len());
    let mut prepared: Vec<Prepared> = Vec::with_capacity(surfaces.len());
    let mut frozen_keys = 0u32;
    for i in 0..=surfaces.len() {
        // Snapshots (a closing window, the old picture of a resize) go in
        // before the surface they stand below.
        for (k, e) in effects.iter().enumerate().filter(|(_, e)| e.at == i) {
            for (draws, target) in [(&e.prev, LayerTarget::Prev), (&e.frozen, LayerTarget::Next)] {
                for d in draws {
                    // Keys of their own: a resize draws the same surfaces
                    // live too.
                    frozen_keys += 1;
                    if let Some(shadow) = d.surface.fx.as_ref().and_then(|f| f.shadow.as_ref()) {
                        let key = SurfaceKey::Shadow(d.surface.id.clone(), u32::MAX - frozen_keys);
                        if let Some(p) = prepare_shadow(
                            &renderer.compose.blank,
                            key,
                            &d.surface.id,
                            shadow,
                            d.dst,
                            d.surface.logical_size,
                            d.opacity,
                            d.bounds,
                            &view,
                            offset,
                        ) {
                            prepared.push(p);
                            layer_of.push(Some((k, target)));
                        }
                    }
                    let key = SurfaceKey::Surface(d.surface.id.clone(), u32::MAX - frozen_keys);
                    if let Some(p) =
                        prepare_frozen(&importer, d, key, &view, offset, &glass_context)
                    {
                        prepared.push(p);
                        layer_of.push(Some((k, target)));
                    }
                }
            }
        }
        let Some(surface) = surfaces.get(i) else {
            break;
        };
        let id = surface.surface.id();
        if !excluded.is_empty() && excluded.iter().any(|(e, _)| *e == id) {
            continue;
        }
        let n = drawn_before.entry(id.clone()).or_insert(0);
        let key = SurfaceKey::Surface(id.clone(), *n);
        let shadow_key = SurfaceKey::Shadow(id.clone(), *n);
        *n += 1;
        let layer = effects
            .iter()
            .position(|e| e.live.contains(&i))
            .map(|k| (k, LayerTarget::Next));
        // A window's shadow, before its lowest surface.
        if let Some(shadow) = surface.fx.as_ref().and_then(|f| f.shadow.as_ref())
            && let Some(p) = prepare_shadow(
                &renderer.compose.blank,
                shadow_key,
                &id,
                shadow,
                surface.dst,
                surface.logical_size,
                surface.opacity,
                surface.bounds,
                &view,
                offset,
            )
        {
            prepared.push(p);
            layer_of.push(layer);
        }
        let previous = last.get(&key).copied();
        if let Some(p) = prepare_surface(
            &importer,
            surface,
            key,
            previous,
            &view,
            offset,
            &glass_context,
        ) {
            prepared.push(p);
            layer_of.push(layer);
        }
    }
    // Over everything, as they are (no shader): the lock's picture fading
    // out after an unlock.
    for d in over {
        frozen_keys += 1;
        let key = SurfaceKey::Surface(d.surface.id.clone(), u32::MAX - frozen_keys);
        if let Some(p) = prepare_frozen(&importer, d, key, &view, offset, &glass_context) {
            prepared.push(p);
            layer_of.push(None);
        }
    }
    // Over everything, the lock's picture too: limen's own signs.
    for (n, (rect, colour)) in renderer.signs.iter().enumerate() {
        if let Some(p) = prepare_sign(
            &renderer.compose.blank,
            n as u32,
            *rect,
            *colour,
            &view,
            offset,
        ) {
            prepared.push(p);
            layer_of.push(None);
        }
    }
    drop(last);
    // Imports the GPU refused: those surface commits are not drawn (until
    // the surface commits again), and the errors count.
    let refused: Vec<(crate::render::Quarantined, String)> =
        std::mem::take(&mut *renderer.import_errors.lock().unwrap());
    for (q, message) in refused {
        renderer.gpu_errors.total += 1;
        if renderer.gpu_errors.fatal {
            panic!("GPU error (LIMEN_GPU_ERRORS_FATAL): {message}");
        }
        tracing::warn!(surface = ?q.0, "{message}; the surface is not drawn until it commits again");
        renderer.gpu_errors.note(message);
        renderer.quarantine.lock().unwrap().push(q);
    }
    // Surfaces entirely in the margins matter only to glass that reads
    // them: without glass on the output, they are left out, so changes on
    // the neighbour's side do not repaint this output.
    let inside = |dst: &[f32; 4]| {
        let (x0, y0) = (view.pad[0] as f32, view.pad[1] as f32);
        let (x1, y1) = (x0 + upright.0 as f32, y0 + upright.1 as f32);
        dst[0] < x1 && dst[1] < y1 && dst[0] + dst[2] > x0 && dst[1] + dst[3] > y0
    };
    if view.pad != [0; 4]
        && !prepared
            .iter()
            .any(|p| !p.drawn.glass.is_empty() && inside(&p.drawn.dst))
    {
        let mut keep = prepared.iter().map(|p| inside(&p.drawn.dst));
        layer_of.retain(|_| keep.next().unwrap_or(false));
        prepared.retain(|p| inside(&p.drawn.dst));
    }
    // Test hook: a surface whose texture passed its import but whose draw
    // the GPU rejects.
    let broken = match renderer.invalid_draw.lock().unwrap().as_ref() {
        Some(crate::render::InvalidDraw::Draw(id)) => Some(id.clone()),
        _ => None,
    };
    if let Some(broken) = broken {
        for p in prepared
            .iter_mut()
            .filter(|p| matches!(&p.drawn.key, SurfaceKey::Surface(id, _) if *id == broken))
        {
            p.bind_group = renderer
                .gpu
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("invalid draw (test hook)"),
                    layout: &renderer.compose.texture_layout,
                    entries: &[],
                });
        }
    }
    if let Some(max) = renderer.max_blur_sigma {
        for glass in prepared.iter_mut().flat_map(|p| p.drawn.glass.iter_mut()) {
            glass.sigma = glass.sigma.min(max * glass.scale);
        }
    }
    // The cursor is laid over the frame by the present pass.
    let cursor = cursors.first().map(|c| present_cursor(c, &view, offset));
    let cursor_key = cursors
        .first()
        .zip(cursor.as_ref())
        .map(|(c, p)| (c.contents.clone(), pixel_rect(p.rect)));
    let cursor_moved = state.cursor != cursor_key;
    let params = PresentParams {
        transform: view.transform,
        offset: (view.pad[0], view.pad[1]),
        size: upright,
    };

    // Window animations: which quads are each one's, where its shader
    // draws, and its values in this frame's pixels.
    let quads_of = |layer_of: &[Option<(usize, LayerTarget)>]| {
        let mut out: Vec<Option<(usize, usize)>> = vec![None; effects.len()];
        for (q, tag) in layer_of.iter().enumerate() {
            if let Some((k, _)) = tag {
                out[*k].get_or_insert((q, q)).1 = q;
            }
        }
        out
    };
    let to_pixels = |r: [f64; 4]| {
        [
            ((r[0] - view.origin[0]) * view.scale + offset[0]) as f32,
            ((r[1] - view.origin[1]) * view.scale + offset[1]) as f32,
            (r[2] * view.scale) as f32,
            (r[3] * view.scale) as f32,
        ]
    };
    // The layers, made by the first frame that needs them (`None` when the
    // card has no memory for them: the windows are then drawn as usual).
    let want_layers = layer_of.iter().any(Option::is_some)
        && effects.iter().any(|e| renderer.effects.has_effect(e));
    if want_layers && state.effect_layers.as_ref().is_none_or(|l| l.size != size) {
        state.effect_layers = None;
        state.effect_layers =
            renderer
                .effects
                .make_layers(&renderer.gpu.device, &state.owner, size);
    }
    let have_layers = want_layers && state.effect_layers.is_some();
    // Where each one's shader draws: the picture and a margin of a quarter
    // of the geometry round it, inside the image; `None` where it is not
    // drawn (no working shader, nothing of it here).
    let canvases: Vec<Option<Rect>> = quads_of(&layer_of)
        .iter()
        .zip(effects)
        .map(|(quads, e)| {
            let (first, last) = (*quads)?;
            if !have_layers || !renderer.effects.has_effect(e) {
                return None;
            }
            let g = to_pixels(e.geometry);
            let mut canvas = Rect::around([
                g[0] - g[2] * 0.25,
                g[1] - g[3] * 0.25,
                g[2] * 1.5,
                g[3] * 1.5,
            ]);
            for p in &prepared[first..=last] {
                canvas = canvas.union(&p.drawn.bounds());
            }
            // A hook may draw anywhere it may reach (the output, for those
            // that move a window).
            if let Some(h) = &e.hook {
                canvas = canvas.union(&Rect::around(to_pixels(h.reach)));
            }
            canvas.intersect(&Rect::of_size(size))
        })
        .collect();
    if layer_of
        .iter()
        .any(|t| matches!(t, Some((k, _)) if canvases[*k].is_none()))
    {
        // An animation no shader draws: its window's live surfaces are
        // drawn as usual, its snapshots not at all.
        let keep: Vec<bool> = layer_of
            .iter()
            .map(|t| match t {
                Some((k, target)) if canvases[*k].is_none() => {
                    *target == LayerTarget::Next && effects[*k].frozen.is_empty()
                }
                _ => true,
            })
            .collect();
        let mut it = keep.iter();
        prepared.retain(|_| *it.next().unwrap());
        let mut it = keep.iter();
        layer_of.retain(|_| *it.next().unwrap());
        for t in &mut layer_of {
            if matches!(t, Some((k, _)) if canvases[*k].is_none()) {
                *t = None;
            }
        }
    }
    let mut effect_draws: Vec<EffectDraw> = Vec::new();
    let mut effect_uniforms: Vec<EffectUniform> = Vec::new();
    let mut effect_lags: Vec<Option<std::sync::Arc<[[f32; 2]]>>> = Vec::new();
    let mut effect_ends: Vec<Option<usize>> = vec![None; prepared.len()];
    for ((quads, e), canvas) in quads_of(&layer_of).iter().zip(effects).zip(&canvases) {
        let (Some((_, last)), Some(canvas)) = (quads, canvas) else {
            continue;
        };
        let v = e.values;
        effect_ends[*last] = Some(effect_draws.len());
        let h = e.hook.as_deref().cloned().unwrap_or_default();
        let geometry = to_pixels(e.geometry);
        // Where a deformed point may go, in window coordinates.
        let reach = to_pixels(h.reach);
        let wc = |x: f32, origin: f32, extent: f32| (x - origin) / extent.max(1e-3);
        let reach = [
            wc(reach[0], geometry[0], geometry[2]),
            wc(reach[1], geometry[1], geometry[3]),
            wc(reach[0] + reach[2], geometry[0], geometry[2]),
            wc(reach[1] + reach[3], geometry[1], geometry[3]),
        ];
        effect_draws.push(EffectDraw {
            kind: e.kind,
            program: e.program,
            slot: effect_uniforms.len() as u32,
            canvas: *canvas,
            grid: h.grid.as_ref().map(|(n, _)| *n),
        });
        effect_lags.push(h.grid.as_ref().map(|(_, l)| l.clone()));
        let p = h.params;
        effect_uniforms.push(EffectUniform {
            window: h.window,
            output: h.output,
            points: [h.origin[0], h.origin[1], h.direction[0], h.direction[1]],
            grid: [
                h.grid.as_ref().map_or(0.0, |(n, _)| *n as f32),
                0.0,
                0.0,
                0.0,
            ],
            reach,
            params: [
                [p[0], p[1], p[2], p[3]],
                [p[4], p[5], p[6], p[7]],
                [p[8], p[9], p[10], p[11]],
                [p[12], p[13], p[14], p[15]],
            ],
            palette: h.palette,
            canvas: [
                canvas.x0 as f32,
                canvas.y0 as f32,
                (canvas.x1 - canvas.x0) as f32,
                (canvas.y1 - canvas.y0) as f32,
            ],
            geometry: to_pixels(e.geometry),
            image: [
                size.0 as f32,
                size.1 as f32,
                if e.prev.is_empty() { 0.0 } else { 1.0 },
                0.0,
            ],
            timing: [v.progress, v.progress_raw, v.time, v.seed],
            sizes: [v.size[0], v.size[1], v.size_from[0], v.size_from[1]],
            sizes_to: [v.size_to[0], v.size_to[1], view.scale as f32, h.focused],
        });
    }
    // What this frame shows of client shaders: one that reads the pointer
    // asks for a frame when the pointer moves; the draws say which were
    // drawn and whether one is animated.
    renderer.material.shown = material::CustomShown {
        pointer: prepared.iter().any(|p| {
            p.drawn
                .glass
                .iter()
                .any(|g| g.custom.as_ref().is_some_and(|c| c.reads_pointer))
        }),
        ..Default::default()
    };
    let animated = !effect_draws.is_empty();
    if !animated {
        // Nothing of them at rest.
        state.effect_layers = None;
    }
    // A frame with animations (or the lock's picture fading out), and the
    // first one after, repaint in full: the damage tracker knows nothing of
    // them.
    let repaint = animated || !over.is_empty();
    if repaint || state.effect_frame {
        state.damage.reset();
    }
    state.effect_frame = repaint;
    let description = FrameDescription {
        size,
        transform: crate::output::transform_index(view.transform),
        background: [background.r, background.g, background.b, background.a],
        surfaces: prepared.iter().map(|p| p.drawn.clone()).collect(),
    };
    let contents: Vec<Option<Region>> = prepared.iter().map(|p| p.content_damage.clone()).collect();
    let previous_keys: Option<HashMap<SurfaceKey, usize>> = state.damage.last().map(|d| {
        d.surfaces
            .iter()
            .enumerate()
            .map(|(i, s)| (s.key.clone(), i))
            .collect()
    });
    let mut damage = state.damage.damage(description, &contents);
    if damage == Damage::None && !cursor_moved {
        return (FrameOutcome::Unchanged, Vec::new());
    }

    if renderer
        .memory
        .take_fault(crate::render::memory::AllocClass::Frame)
    {
        // Test hook: the card had no memory for the frame's working image
        // (`render::memory`), as if it were being made now.
        state.working = None;
        renderer.memory.simulate();
        return (FrameOutcome::Failed, Vec::new());
    }
    if state
        .working
        .as_ref()
        .is_none_or(|w| w.size != size || w.params != params)
    {
        state.working = Some(create_working_image(renderer, &state.owner, size, params));
        damage = Damage::Full;
    }
    // Only the cursor changed: nothing is composed, the present pass
    // repaints where it was and is.
    let compose = damage != Damage::None;
    let working = state.working.as_ref().unwrap();
    let quads: Vec<Quad<'_>> = prepared
        .iter()
        .map(|p| Quad {
            bind_group: &p.bind_group,
            dst: p.drawn.dst,
            src: p.drawn.uv,
            opacity: p.drawn.opacity,
            opaque: p.drawn.opaque,
            clip: p.drawn.clip,
            fx: p.drawn.fx,
        })
        .collect();

    let mut encoder = renderer
        .gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame"),
        });
    let timed = renderer
        .gpu_timer
        .as_ref()
        .is_some_and(|t| t.begin(&mut encoder));
    renderer.frame_stats.frames += 1;
    let glass: Vec<&[material::GlassRegion]> =
        prepared.iter().map(|p| p.drawn.glass.as_slice()).collect();
    let dsts: Vec<[f32; 4]> = prepared.iter().map(|p| p.drawn.dst).collect();
    let covers: Vec<Cover> = prepared.iter().map(|p| p.cover).collect();
    let keys: Vec<&SurfaceKey> = prepared.iter().map(|p| &p.drawn.key).collect();
    // For the plan, an animated window's last quad stands for all its
    // shader draws: glass above that reads anything there takes a capture
    // after it.
    let mut plan_dsts = dsts.clone();
    for (q, end) in effect_ends.iter().enumerate() {
        if let Some(k) = end {
            let c = effect_draws[*k].canvas.bounds();
            let d = plan_dsts[q];
            let (x0, y0) = (c[0].min(d[0]), c[1].min(d[1]));
            let (x1, y1) = (c[2].max(d[0] + d[2]), c[3].max(d[1] + d[3]));
            plan_dsts[q] = [x0, y0, x1 - x0, y1 - y0];
        }
    }
    // Lean while the card is short of memory: no glass capture
    // (`render::memory`).
    let plan = material::plan_layers(
        &plan_dsts,
        &glass,
        size,
        high_contrast || renderer.material.lean,
    );
    // The pyramid of the right kind for this frame's glass (before the
    // repaint is planned: a pyramid let go of takes its captures again).
    state
        .glass
        .fit(&plan, renderer.material.fine_ladder, frame.now);
    // Surfaces in both frames: (this frame, last frame).
    let matched: Vec<(usize, usize)> = match &previous_keys {
        Some(previous) => keys
            .iter()
            .enumerate()
            .filter_map(|(i, k)| previous.get(*k).map(|&o| (i, o)))
            .collect(),
        None => Vec::new(),
    };
    let repainting = match &damage {
        Damage::Partial(changes) => Repainting::Partial {
            changes,
            matched: &matched,
        },
        _ => Repainting::Full,
    };
    let mut repaint = std::mem::take(&mut state.repaint);
    let reference = renderer.reference;
    let no_covers = vec![Cover::default(); covers.len()];
    // With animations nothing is hidden by what is above: a shader may draw
    // a window anywhere, or let what is behind it through.
    let uncovered = reference || animated;
    let targets: Vec<LayerTarget> = layer_of
        .iter()
        .map(|t| t.map_or(LayerTarget::Working, |(_, t)| t))
        .collect();
    if compose {
        material::plan_repaint(
            &mut repaint,
            &plan,
            &dsts,
            if uncovered { &no_covers } else { &covers },
            &keys,
            size,
            repainting,
            state.glass.persisted().filter(|_| !uncovered),
        );
        if animated {
            renderer
                .effects
                .upload(&renderer.gpu, &effect_uniforms, &effect_lags);
        }
        let encode = state
            .effect_layers
            .as_ref()
            .filter(|_| animated)
            .map(|layers| EffectEncode {
                targets: &targets,
                ends: &effect_ends,
                draws: &effect_draws,
                layers,
            });
        material::encode_layers(
            renderer,
            &mut state.glass,
            &mut encoder,
            Working {
                owner: &state.owner,
                texture: &working.texture,
                view: &working.view,
                size,
            },
            background,
            &quads,
            &plan,
            &repaint,
            encode.as_ref(),
        );
    } else {
        repaint.region.clear();
    }
    // Where the cursor was and is, when it moved or changed.
    let mut changed = repaint.region.clone();
    if cursor_moved {
        for r in state
            .cursor
            .iter()
            .map(|(_, r)| *r)
            .chain(cursor_key.iter().map(|(_, r)| *r))
        {
            changed.add(Rect::new(r[0], r[1], r[2], r[3]));
        }
    }
    if renderer
        .invalid_draw
        .lock()
        .unwrap()
        .take_if(|d| *d == crate::render::InvalidDraw::Scissor)
        .is_some()
    {
        // Test hook: a scissor beyond the working image, which wgpu
        // rejects (as it did a glass capture's repaint past the output's edge).
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("invalid scissor (test hook)"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &working.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_scissor_rect(size.0, 0, 1, 1);
    }

    // What this frame changed in the target's orientation, and what the
    // target needs: that, and what it missed since it was drawn.
    let whole = Rect::of_size(target_size);
    let mut frame_damage = Region::new();
    if matches!(damage, Damage::Full) {
        frame_damage.add(whole);
    } else {
        let frame = Rect::new(
            view.pad[0] as i32,
            view.pad[1] as i32,
            (view.pad[0] + upright.0) as i32,
            (view.pad[1] + upright.1) as i32,
        );
        for r in changed.rects() {
            if let Some(r) = r.intersect(&frame) {
                let local = Rect::new(
                    r.x0 - frame.x0,
                    r.y0 - frame.y0,
                    r.x1 - frame.x0,
                    r.y1 - frame.y0,
                );
                frame_damage.add(crate::output::frame_rect(view.transform, local, upright));
            }
        }
    }
    state.repaint = repaint;
    // A frame of the swapchain also repaints what frames drawn outside it
    // repainted since its last one.
    let chained = target.is_none_or(|t| t.chained);
    if chained && !state.carry.is_empty() {
        let carried = std::mem::take(&mut state.carry);
        frame_damage.add_region(&carried);
    }
    if let Some(target) = target {
        let age = target.age as usize;
        let mut present = frame_damage.clone();
        if age == 0 || age > state.history.len() + 1 {
            present = Region::from_rect(whole);
        } else {
            for older in state.history.iter().take(age - 1) {
                present.add_region(older);
            }
        }
        let present = present.clipped(&whole);
        let full = present.covers(&whole);
        renderer.present.encode(
            &renderer.gpu.device,
            &mut encoder,
            &working.present_input,
            target.view,
            target.format,
            target.encoding,
            (!full).then_some(present.rects()),
            target_size,
            cursor.as_ref(),
            &[],
        );
        renderer.frame_stats.pass();
        let drawn = [whole];
        for r in if full { &drawn[..] } else { present.rects() } {
            renderer.frame_stats.draw(r.area());
        }
    }
    if chained {
        state.history.push_front(frame_damage.clone());
        state.history.truncate(HISTORY);
    } else {
        state.carry.add_region(&frame_damage);
    }
    state.last_damage = frame_damage;
    state.cursor = cursor_key;
    if timed && let Some(timer) = renderer.gpu_timer.as_mut() {
        timer.end(&mut encoder);
    }

    // Client dmabufs come from the client's driver before the frame and go
    // back after it, in the same submission (see `render::dmabuf`).
    let mut dmabufs: Vec<&DmabufTexture> = Vec::new();
    for texture in prepared.iter().filter_map(|p| p.dmabuf.as_deref()) {
        if !dmabufs.iter().any(|t| std::ptr::eq(*t, texture)) {
            dmabufs.push(texture);
        }
    }
    // Those acquired for the first time now: if the submission is
    // rejected, their acquire never happened.
    let first_acquires: Vec<std::sync::Arc<DmabufTexture>> = prepared
        .iter()
        .filter_map(|p| p.dmabuf.as_ref())
        .filter(|t| !t.was_acquired())
        .cloned()
        .collect();
    let mut buffers = Vec::with_capacity(3);
    let barriers = renderer.dmabuf.as_ref().filter(|_| !dmabufs.is_empty());
    if let Some(importer) = barriers {
        buffers.push(importer.encode_barriers(&renderer.gpu.device, &dmabufs, Ownership::Acquire));
    }
    buffers.push(encoder.finish());
    if let Some(importer) = barriers {
        buffers.push(importer.encode_barriers(&renderer.gpu.device, &dmabufs, Ownership::Release));
    }
    renderer.gpu.submit(buffers);
    renderer.material.watch.submitted();
    renderer.retirement.frame_submitted(&renderer.gpu);
    drop(quads);
    drop(prepared);
    (FrameOutcome::Rendered, first_acquires)
}

/// The damage check (`render::verify`): renders the frame again in full
/// into the reference images and compares. Panics on a difference.
#[allow(clippy::too_many_arguments)]
fn check_against_full_repaint(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    target: Option<RenderTarget<'_>>,
    target_size: (u32, u32),
    view: FrameView,
    background: LinearRgba,
    surfaces: &[SceneSurface],
    cursors: &[crate::cursor::CursorDraw],
    effects: &[FrameEffect],
    over: &[FrozenDraw],
) {
    let mut shadow = state.shadow.take().unwrap_or_default();
    shadow.reset_damage();
    let saved = (renderer.frame_stats, renderer.material.stats);
    renderer.reference = true;
    let device = renderer.gpu.device.clone();
    let reference_target = target
        .as_ref()
        .map(|t| super::verify::reference_target(&device, &mut state.shadow_target, t));
    let (_, errors) = errors::catch(&device, || {
        render_attempt(
            renderer,
            &mut shadow,
            reference_target,
            target_size,
            view,
            background,
            surfaces,
            cursors,
            &[],
            effects,
            over,
        )
    });
    renderer
        .gpu_errors
        .record("the damage check's reference frame", &errors);
    renderer.reference = false;
    (renderer.frame_stats, renderer.material.stats) = saved;
    renderer.verified_frames += 1;
    let mut errors = Vec::new();
    if let (Some(a), Some(b)) = (state.working.as_ref(), shadow.working.as_ref())
        && let Err(e) = super::verify::compare(renderer, "working image", &a.texture, &b.texture)
    {
        errors.push(e);
    }
    if let (Some(a), Some((b, _))) = (
        super::verify::readable(target.as_ref().and_then(|t| t.texture)),
        state.shadow_target.as_ref(),
    ) && let Err(e) = super::verify::compare(renderer, "output image", a, b)
    {
        errors.push(e);
    }
    state.shadow = Some(shadow);
    assert!(
        errors.is_empty(),
        "damage-tracked frame differs from the full repaint: {}",
        errors.join("; ")
    );
}

/// The client buffer a quad shows, for direct scan-out: its dmabuf and the
/// buffer to hold while it is on the screen.
pub type ScanoutBuffer = (
    smithay::backend::allocator::dmabuf::Dmabuf,
    smithay::backend::renderer::utils::Buffer,
);

/// The frame's quads as direct scan-out sees them (`backend::drm::planes`),
/// in the frame's pixels, with the client dmabuf of each that shows one.
pub fn scanout_quads(
    renderer: &Renderer,
    surfaces: &[SceneSurface],
    cursors: &[crate::cursor::CursorDraw],
    view: FrameView,
) -> Vec<(
    crate::backend::drm::planes::ScanoutQuad,
    Option<ScanoutBuffer>,
)> {
    use crate::backend::drm::planes::ScanoutQuad;
    use smithay::backend::allocator::Buffer as _;
    let importer = importer(renderer);
    let offset = [f64::from(view.pad[0]), f64::from(view.pad[1])];
    let local = |dst: [f32; 4]| {
        [
            dst[0] - view.pad[0] as f32,
            dst[1] - view.pad[1] as f32,
            dst[2],
            dst[3],
        ]
    };
    let mut out = Vec::with_capacity(surfaces.len() + cursors.len());
    for surface in surfaces {
        let key = SurfaceKey::Surface(surface.surface.id(), 0);
        let plain = material::GlassContext::plain(false);
        let Some(p) = prepare_surface(&importer, surface, key, None, &view, offset, &plain) else {
            continue;
        };
        let buffer = with_states(&surface.surface, |states| {
            let state = states.data_map.get::<RendererSurfaceStateUserData>()?;
            let state = state.lock().unwrap();
            let buffer = state.buffer()?.clone();
            let dmabuf = smithay::wayland::dmabuf::get_dmabuf(&buffer).ok()?.clone();
            Some((dmabuf, buffer))
        });
        if let Some(shadow) = surface.fx.as_ref().and_then(|f| f.shadow.as_ref())
            && let Some(s) = prepare_shadow(
                &renderer.compose.blank,
                SurfaceKey::Shadow(surface.surface.id(), 0),
                &surface.surface.id(),
                shadow,
                surface.dst,
                surface.logical_size,
                surface.opacity,
                surface.bounds,
                &view,
                offset,
            )
        {
            out.push((
                ScanoutQuad {
                    dst: local(s.drawn.dst),
                    cursor: false,
                    dmabuf: None,
                    opaque: false,
                    opacity: s.drawn.opacity,
                    clipped: true,
                    glass: false,
                    plain: false,
                },
                None,
            ));
        }
        let d = p.drawn;
        let covered = p.cover.iter().any(|c| c.contains(&Rect::around(d.dst)));
        out.push((
            ScanoutQuad {
                dst: local(d.dst),
                cursor: false,
                dmabuf: buffer.as_ref().map(|(b, _)| {
                    let size = b.size();
                    (
                        b.format().code as u32,
                        u64::from(b.format().modifier),
                        (size.w as u32, size.h as u32),
                    )
                }),
                opaque: d.opaque || covered,
                opacity: d.opacity,
                // A window's colour is drawn by the compose pass only.
                clipped: d.clip.is_some() || d.fx != QuadFx::None,
                glass: !d.glass.is_empty(),
                plain: d.uv == UvMap::rect([0.0, 0.0, 1.0, 1.0]),
            },
            buffer,
        ));
    }
    for cursor in cursors {
        out.push((
            ScanoutQuad {
                dst: local(working_rect(cursor.dst, &view, offset)),
                cursor: true,
                dmabuf: None,
                opaque: false,
                opacity: 1.0,
                clipped: false,
                glass: false,
                plain: false,
            },
            None,
        ));
    }
    out
}

fn create_working_image(
    renderer: &Renderer,
    owner: &str,
    size: (u32, u32),
    params: PresentParams,
) -> WorkingImage {
    let texture = super::accounting::texture(
        &renderer.gpu.device,
        super::accounting::Kind::Output,
        owner,
        "working image",
        &wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: WORKING_FORMAT,
            // COPY_SRC: the backdrop is copied out of it.
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        },
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let present_input = renderer.present.input(&renderer.gpu.device, &view, params);
    WorkingImage {
        size,
        params,
        texture,
        view,
        present_input,
    }
}

/// Who a surface's texture is for, in the GPU memory report
/// (`render::accounting`): its role, node and `wl_surface`.
fn surface_owner(surface: &SceneSurface) -> String {
    use crate::scene::tree::Owner;
    let (role, node) = match surface.owner {
        Owner::Window(n) => ("window", Some(n)),
        Owner::Decoration(n) => ("decoration", Some(n)),
        Owner::Shell(n) => ("shell", Some(n)),
        Owner::View(n) => ("view", Some(n)),
        Owner::Layer(n) => ("layer", Some(n)),
        Owner::Cursor => ("cursor", None),
        Owner::Lock => ("lock", None),
    };
    let id = surface.surface.id().protocol_id();
    match node {
        Some(n) => format!("{role} {} wl_surface@{id}", n.0),
        None => format!("{role} wl_surface@{id}"),
    }
}

/// Imports the surface's current buffer if it is not on the GPU yet, and
/// works out where it lands. `previous` is the contents this output drew
/// of it last time, if it drew it.
fn prepare_surface(
    importer: &Importer<'_>,
    surface: &SceneSurface,
    key: SurfaceKey,
    previous: Option<&ImportedFrom>,
    frame_view: &FrameView,
    offset: [f64; 2],
    glass: &material::GlassContext<'_>,
) -> Option<Prepared> {
    let scale = frame_view.scale;
    with_states(&surface.surface, |states| {
        let renderer_state = states.data_map.get::<RendererSurfaceStateUserData>()?;
        let renderer_state = renderer_state.lock().unwrap();
        let view = renderer_state.view()?;
        let buffer = renderer_state.buffer()?;
        let buffer_size = renderer_state.buffer_size()?;
        if buffer_size.w <= 0 || buffer_size.h <= 0 || view.dst.w <= 0 || view.dst.h <= 0 {
            return None;
        }
        if surface.opacity <= 0.0 || surface.dst[2] <= 0.0 || surface.dst[3] <= 0.0 {
            return None;
        }
        let commit = renderer_state.current_commit();
        let id = surface.surface.id();
        {
            // A commit whose draw the GPU rejected is not drawn; a newer
            // one of the surface is tried again.
            let mut quarantine = importer.quarantine.lock().unwrap();
            quarantine.retain(|(q, c)| *q != id || *c == commit);
            if quarantine.iter().any(|(q, _)| *q == id) {
                return None;
            }
        }

        states
            .data_map
            .insert_if_missing_threadsafe(SurfaceTextureSlot::default);
        let mut slot = states.data_map.get::<SurfaceTextureSlot>()?.lock().unwrap();
        if slot.as_ref().is_some_and(|t| t.device != importer.gpu.id) {
            // Made on a device that was lost (`crate::gpu_loss`): the
            // buffer the surface still holds is imported again, in full.
            *slot = None;
        }
        let wanted = ImportedFrom {
            buffer: buffer.id(),
            commit,
        };
        // A buffer that could not be imported (too large, a bad dmabuf) is
        // not tried, nor logged, again every frame.
        states
            .data_map
            .insert_if_missing_threadsafe(RefusedImport::default);
        let refused = states.data_map.get::<RefusedImport>()?;
        if refused.lock().unwrap().as_ref() == Some(&wanted) {
            return None;
        }
        // A buffer the card had no memory to import: the surface keeps its
        // last content until the next try (`render::memory`).
        states
            .data_map
            .insert_if_missing_threadsafe(|| Mutex::new(None::<ImportShort>));
        let short = states.data_map.get::<Mutex<Option<ImportShort>>>()?;
        let waiting = {
            let mut short = short.lock().unwrap();
            if short.as_ref().is_some_and(|s| s.wanted != wanted) {
                // A newer commit: tried at once.
                *short = None;
            }
            short.as_ref().is_some_and(|s| Instant::now() < s.next)
        };
        if !waiting && slot.as_ref().map(|t| &t.source) != Some(&wanted) {
            // What the client damaged since the contents the texture holds.
            let damage: Option<Vec<[i32; 4]>> = slot.as_ref().map(|t| {
                renderer_state
                    .damage_since(Some(t.source.commit))
                    .iter()
                    .map(|r| [r.loc.x, r.loc.y, r.size.w, r.size.h])
                    .collect()
            });
            let invalid = importer
                .invalid_draw
                .lock()
                .unwrap()
                .take_if(|d| *d == crate::render::InvalidDraw::Import(id.clone()))
                .is_some();
            // In an error scope of its own: a buffer the GPU refuses (too
            // large, for one) is this surface's failure, not the frame's.
            let previous = slot.take();
            let owner = surface_owner(surface);
            // What the surface shows if the card has no memory for the new
            // buffer (shared handles: a reused texture is the same one,
            // which an upload the card refused left as it was).
            let last = previous.clone();
            // Test hook: the card refuses the upload's memory before
            // anything is written (`render::memory`).
            let fault = importer
                .memory
                .take_fault(crate::render::memory::AllocClass::Import);
            let (imported, errors) = errors::catch(&importer.gpu.device, || {
                if fault {
                    return Err(ImportError::Unknown);
                }
                if invalid {
                    // Test hook: what a client's oversized buffer does.
                    let _ = importer
                        .gpu
                        .device
                        .create_texture(&wgpu::TextureDescriptor {
                            label: Some("invalid import (test hook)"),
                            size: wgpu::Extent3d {
                                width: importer.gpu.device.limits().max_texture_dimension_2d + 1,
                                height: 1,
                                depth_or_array_layers: 1,
                            },
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format: wgpu::TextureFormat::Bgra8Unorm,
                            usage: wgpu::TextureUsages::TEXTURE_BINDING,
                            view_formats: &[],
                        });
                }
                importer.import_buffer(&owner, buffer, commit, previous, damage.as_deref())
            });
            let oom = fault || crate::render::memory::out_of_memory(&errors);
            if oom {
                // Nothing made for it is kept; the last content stays (its
                // own source, so the next try uploads again).
                drop(imported);
                *slot = last;
                let mut short = short.lock().unwrap();
                let tries = short.as_ref().map_or(0, |s| s.tries) + 1;
                let wait = ImportShort::wait(tries);
                *short = Some(ImportShort {
                    wanted: wanted.clone(),
                    next: Instant::now() + wait,
                    tries,
                });
                importer.memory.refused(
                    crate::render::memory::AllocClass::Import,
                    "a client buffer's texture",
                );
                importer.memory.retry_after(wait);
            } else {
                *short.lock().unwrap() = None;
                match imported {
                    Ok(texture) if errors.is_empty() => *slot = Some(texture),
                    Ok(_) => {
                        let message = errors
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("; ");
                        importer
                            .import_errors
                            .lock()
                            .unwrap()
                            .push(((id, commit), format!("importing a buffer: {message}")));
                        return None;
                    }
                    Err(err) => {
                        tracing::warn!(surface = ?surface.surface.id(), "cannot import buffer: {err}");
                        *refused.lock().unwrap() = Some(wanted);
                        return None;
                    }
                }
            }
        }
        let texture = slot.as_ref()?;

        // Logical to physical pixels of the output (from its origin, plus
        // the margin); edges land on whole pixels so that fractional scales
        // stay sharp.
        let dst = working_rect(surface.dst, frame_view, offset);
        // A confined surface (`limen_node_v1.set_output`) is cut to its
        // bounds: the quad shrinks and its texture coordinates with it, so
        // the pixels inside sample exactly what they would uncut.
        let crop = match surface.bounds {
            None => None,
            Some(_) => {
                let drawn = surface.drawn();
                if drawn[2] <= 0.0 || drawn[3] <= 0.0 {
                    return None;
                }
                let b = working_rect(drawn, frame_view, offset);
                let x0 = b[0].max(dst[0]);
                let y0 = b[1].max(dst[1]);
                let x1 = (b[0] + b[2]).min(dst[0] + dst[2]);
                let y1 = (b[1] + b[3]).min(dst[1] + dst[3]);
                if x1 <= x0 || y1 <= y0 {
                    return None;
                }
                Some([x0, y0, x1 - x0, y1 - y0])
            }
        };
        let clip = surface.clip.map(|c| QuadClip {
            rect: {
                let [x, y, w, h] = c.rect;
                [
                    ((x - frame_view.origin[0]) * scale + offset[0]) as f32,
                    ((y - frame_view.origin[1]) * scale + offset[1]) as f32,
                    (w * scale) as f32,
                    (h * scale) as f32,
                ]
            },
            radii: c.radii.map(|v| (v * scale) as f32),
        });
        let fx = surface.fx.as_deref();
        let clip = with_corner_clip(clip, fx, dst, surface.logical_size);
        let transform = renderer_state.buffer_transform();
        let full_uv = surface_uv(view.src, buffer_size, transform, texture.y_inverted);
        let uv = match crop {
            None => full_uv,
            Some(c) => crop_uv(&full_uv, dst, c),
        };
        let opacity = surface.opacity * crate::protocol::surface::alpha_multiplier(states);
        // The client's damage since the contents this output drew, when
        // only the contents changed (the damage tracker decides that).
        let content_damage = previous.filter(|p| **p != wanted).and_then(|p| {
            let rects = renderer_state.damage_since(Some(p.commit));
            let buffer_uv = surface_uv(view.src, buffer_size, transform, false);
            buffer_damage_to_frame(
                rects.iter().map(|r| [r.loc.x, r.loc.y, r.size.w, r.size.h]),
                texture.size,
                &buffer_uv,
                dst,
            )
            .map(|region| match crop {
                Some(c) => region.clipped(&Rect::around(c)),
                None => region,
            })
        });
        let mut cover = surface_cover(
            dst,
            clip,
            opacity,
            texture.opaque,
            renderer_state.opaque_regions(),
            view.dst,
            texture.size,
            &full_uv,
        );
        if let Some(c) = crop {
            let inside = Rect::inside_bounds([c[0], c[1], c[0] + c[2], c[1] + c[3]]);
            for r in &mut cover.rects {
                *r = r.intersect(&inside).unwrap_or_default();
            }
        }
        Some(Prepared {
            bind_group: texture.bind_group.clone(),
            dmabuf: texture.dmabuf().cloned(),
            content_damage,
            cover,
            drawn: DrawnSurface {
                key,
                contents: texture.source.clone(),
                dst: crop.unwrap_or(dst),
                src: view.src,
                uv,
                opaque: texture.opaque,
                opacity,
                clip,
                fx: quad_fx(fx),
                glass: {
                    let mapping = SurfaceMapping {
                        dst,
                        logical: surface.logical_size,
                        opacity,
                        clip,
                        bounds: crop,
                    };
                    let mut regions = window_blur(fx, mapping, glass);
                    regions.extend(material::surface_glass(states, mapping, glass));
                    regions
                },
            },
        })
    })
}

/// The colour operations of a window's surface as the compose pass takes
/// them (`scene::fx`).
fn quad_fx(fx: Option<&SurfaceFx>) -> QuadFx {
    match fx.and_then(|f| f.color) {
        Some(c) => QuadFx::Color {
            saturation: c.saturation,
            brightness: c.brightness,
            tint: c.tint,
            dim: c.dim,
        },
        None => QuadFx::None,
    }
}

/// A shape in a surface's logical pixels, in the working image's pixels,
/// for a surface drawn at `dst` whose logical size is `logical`.
fn shape_pixels(shape: &LocalShape, dst: [f32; 4], logical: [f64; 2]) -> QuadClip {
    let sx = f64::from(dst[2]) / logical[0].max(1e-9);
    let sy = f64::from(dst[3]) / logical[1].max(1e-9);
    let m = 0.5 * (sx + sy);
    let [x, y, w, h] = shape.rect;
    QuadClip {
        rect: [
            (f64::from(dst[0]) + x * sx) as f32,
            (f64::from(dst[1]) + y * sy) as f32,
            (w * sx) as f32,
            (h * sy) as f32,
        ],
        radii: shape.radii.map(|r| (r * m) as f32),
    }
}

/// The node's clip and a window's corner clip as one rounded rectangle:
/// their intersection, each corner rounded by the larger radius of the two
/// clips whose corner it is.
fn with_corner_clip(
    clip: Option<QuadClip>,
    fx: Option<&SurfaceFx>,
    dst: [f32; 4],
    logical: [f64; 2],
) -> Option<QuadClip> {
    let Some(shape) = fx.and_then(|f| f.clip.as_ref()) else {
        return clip;
    };
    let corner = shape_pixels(shape, dst, logical);
    let Some(node) = clip else {
        return Some(corner);
    };
    let edges = |c: &QuadClip| {
        [
            c.rect[0],
            c.rect[1],
            c.rect[0] + c.rect[2],
            c.rect[1] + c.rect[3],
        ]
    };
    let (a, b) = (edges(&node), edges(&corner));
    let r = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    let rect = [r[0], r[1], (r[2] - r[0]).max(0.0), (r[3] - r[1]).max(0.0)];
    // top-left, top-right, bottom-right, bottom-left: which edges meet there.
    let corners = [(0, 1), (2, 1), (2, 3), (0, 3)];
    let near = |x: f32, y: f32| (x - y).abs() < 0.5;
    let mut radii = [0.0f32; 4];
    for (i, (ex, ey)) in corners.iter().enumerate() {
        for (c, e) in [(&node, a), (&corner, b)] {
            if near(e[*ex], r[*ex]) && near(e[*ey], r[*ey]) {
                radii[i] = radii[i].max(c.radii[i]);
            }
        }
    }
    Some(QuadClip { rect, radii })
}

/// The glass of a window's blur behind it (`scene::fx`): one built-in glass
/// region in the surface's shape, under its own regions.
fn window_blur(
    fx: Option<&SurfaceFx>,
    mapping: SurfaceMapping,
    context: &material::GlassContext<'_>,
) -> Vec<material::GlassRegion> {
    let Some(blur) = fx.and_then(|f| f.blur.as_ref()) else {
        return Vec::new();
    };
    let region = crate::protocol::materials::MaterialRegion::window_blur(
        blur.shape.rect,
        blur.shape.radii,
        blur.sigma,
        blur.tint,
        blur.saturation,
    );
    material::glass_of(&[region], &[], mapping, context)
}

/// A window's shadow as a quad of its own (`QuadFx::Shadow`), drawn before
/// the surface it belongs to: the shape (in the surface's logical pixels)
/// moved, grown and blurred, over the pixels it reaches.
#[allow(clippy::too_many_arguments)]
fn prepare_shadow(
    blank: &wgpu::BindGroup,
    key: SurfaceKey,
    id: &ObjectId,
    shadow: &LocalShadow,
    surface_dst: [f64; 4],
    logical: [f64; 2],
    opacity: f32,
    bounds: Option<[f64; 4]>,
    frame_view: &FrameView,
    offset: [f64; 2],
) -> Option<Prepared> {
    if opacity <= 0.0 || logical[0] <= 0.0 || logical[1] <= 0.0 {
        return None;
    }
    let dst = working_rect(surface_dst, frame_view, offset);
    if dst[2] <= 0.0 || dst[3] <= 0.0 {
        return None;
    }
    let shape = shape_pixels(&shadow.shape, dst, logical);
    let m = 0.5 * (f64::from(dst[2]) / logical[0] + f64::from(dst[3]) / logical[1]);
    let sigma = (shadow.sigma * m) as f32;
    let spread = (shadow.spread * m) as f32;
    let dx = (shadow.offset[0] * m) as f32;
    let dy = (shadow.offset[1] * m) as f32;
    // Where it reaches: the moved, grown shape and three σ, on whole pixels.
    let reach = spread + 3.0 * sigma + 1.0;
    let x0 = (shape.rect[0] + dx.min(0.0) - reach).floor();
    let y0 = (shape.rect[1] + dy.min(0.0) - reach).floor();
    let x1 = (shape.rect[0] + shape.rect[2] + dx.max(0.0) + reach).ceil();
    let y1 = (shape.rect[1] + shape.rect[3] + dy.max(0.0) + reach).ceil();
    let mut quad = [x0, y0, x1 - x0, y1 - y0];
    if let Some(b) = bounds {
        let b = working_rect(b, frame_view, offset);
        let (bx0, by0) = (b[0].max(quad[0]), b[1].max(quad[1]));
        let bx1 = (b[0] + b[2]).min(quad[0] + quad[2]);
        let by1 = (b[1] + b[3]).min(quad[1] + quad[3]);
        if bx1 <= bx0 || by1 <= by0 {
            return None;
        }
        quad = [bx0, by0, bx1 - bx0, by1 - by0];
    }
    Some(Prepared {
        bind_group: blank.clone(),
        dmabuf: None,
        content_damage: None,
        cover: Cover::default(),
        drawn: DrawnSurface {
            key,
            contents: ImportedFrom {
                buffer: id.clone(),
                commit: Default::default(),
            },
            dst: quad,
            src: Default::default(),
            uv: UvMap::rect([0.0; 4]),
            opaque: false,
            opacity,
            clip: Some(shape),
            fx: QuadFx::Shadow {
                sigma,
                spread,
                offset: [dx, dy],
                color: shadow.color,
            },
            glass: Vec::new(),
        },
    })
}

/// A solid, opaque rectangle (`Renderer::signs`): a quad of the blank
/// texel, made opaque and given its colour by the colour effect.
fn prepare_sign(
    blank: &wgpu::BindGroup,
    n: u32,
    rect: [f64; 4],
    colour: [f32; 3],
    frame_view: &FrameView,
    offset: [f64; 2],
) -> Option<Prepared> {
    let dst = working_rect(rect, frame_view, offset);
    if dst[2] <= 0.0 || dst[3] <= 0.0 {
        return None;
    }
    Some(Prepared {
        bind_group: blank.clone(),
        dmabuf: None,
        content_damage: None,
        cover: Cover::default(),
        drawn: DrawnSurface {
            key: SurfaceKey::Sign(n),
            contents: ImportedFrom {
                buffer: ObjectId::null(),
                commit: Default::default(),
            },
            dst,
            src: Default::default(),
            uv: UvMap::rect([0.0; 4]),
            opaque: true,
            opacity: 1.0,
            clip: None,
            fx: QuadFx::Color {
                saturation: 1.0,
                brightness: 1.0,
                tint: [0.0; 4],
                dim: [colour[0], colour[1], colour[2], 1.0],
            },
            glass: Vec::new(),
        },
    })
}

/// A surface of a window's snapshot (`render::effects`), placed by `draw`,
/// as [`prepare_surface`] gives a live one: no import (its texture is kept),
/// no client damage, nothing hidden by it (frames with animations repaint in
/// full and cull nothing).
fn prepare_frozen(
    importer: &Importer<'_>,
    draw: &FrozenDraw,
    key: SurfaceKey,
    frame_view: &FrameView,
    offset: [f64; 2],
    glass: &material::GlassContext<'_>,
) -> Option<Prepared> {
    let frozen = &draw.surface;
    let texture = &frozen.texture;
    // Made on a device that was lost: nothing to draw.
    if texture.device != importer.gpu.id {
        return None;
    }
    if draw.opacity <= 0.0 || draw.dst[2] <= 0.0 || draw.dst[3] <= 0.0 {
        return None;
    }
    let scale = frame_view.scale;
    let dst = working_rect(draw.dst, frame_view, offset);
    let crop = match draw.bounds {
        None => None,
        Some([bx, by, bw, bh]) => {
            let [x, y, w, h] = draw.dst;
            let x0 = x.max(bx);
            let y0 = y.max(by);
            let x1 = (x + w).min(bx + bw);
            let y1 = (y + h).min(by + bh);
            if x1 <= x0 || y1 <= y0 {
                return None;
            }
            let b = working_rect([x0, y0, x1 - x0, y1 - y0], frame_view, offset);
            let x0 = b[0].max(dst[0]);
            let y0 = b[1].max(dst[1]);
            let x1 = (b[0] + b[2]).min(dst[0] + dst[2]);
            let y1 = (b[1] + b[3]).min(dst[1] + dst[3]);
            if x1 <= x0 || y1 <= y0 {
                return None;
            }
            Some([x0, y0, x1 - x0, y1 - y0])
        }
    };
    let clip = draw.clip.map(|c| QuadClip {
        rect: {
            let [x, y, w, h] = c.rect;
            [
                ((x - frame_view.origin[0]) * scale + offset[0]) as f32,
                ((y - frame_view.origin[1]) * scale + offset[1]) as f32,
                (w * scale) as f32,
                (h * scale) as f32,
            ]
        },
        radii: c.radii.map(|v| (v * scale) as f32),
    });
    let fx = frozen.fx.as_deref();
    let clip = with_corner_clip(clip, fx, dst, frozen.logical_size);
    let uv = match crop {
        None => frozen.uv,
        Some(c) => crop_uv(&frozen.uv, dst, c),
    };
    let opacity = draw.opacity * frozen.alpha;
    Some(Prepared {
        bind_group: texture.bind_group.clone(),
        dmabuf: texture.dmabuf().cloned(),
        content_damage: None,
        cover: Cover::default(),
        drawn: DrawnSurface {
            key,
            contents: texture.source.clone(),
            dst: crop.unwrap_or(dst),
            src: frozen.src,
            uv,
            opaque: texture.opaque,
            opacity,
            clip,
            fx: quad_fx(fx),
            glass: {
                let mapping = SurfaceMapping {
                    dst,
                    logical: frozen.logical_size,
                    opacity,
                    clip,
                    bounds: crop,
                };
                let mut regions = window_blur(fx, mapping, glass);
                regions.extend(material::glass_of(
                    &frozen.regions,
                    &frozen.blur,
                    mapping,
                    glass,
                ));
                regions
            },
        },
    })
}

/// Where a surface drawn at `dst` hides what is below it: nowhere unless
/// its opacity is 1; then the whole quad for a buffer without alpha, else
/// the client's opaque region (in surface coordinates of the view's size
/// `view_size`), shrunk by a texel and a pixel where the buffer is scaled
/// (filtering mixes in the neighbours); inside the node's clip, without its
/// rounded corners. At most two rectangles.
#[allow(clippy::too_many_arguments)]
fn surface_cover(
    dst: [f32; 4],
    clip: Option<QuadClip>,
    opacity: f32,
    opaque: bool,
    opaque_regions: Option<&[smithay::utils::Rectangle<i32, smithay::utils::Logical>]>,
    view_size: smithay::utils::Size<i32, smithay::utils::Logical>,
    texture: (u32, u32),
    uv: &UvMap,
) -> Cover {
    let mut cover = Cover::default();
    if opacity < 1.0 || dst[2] <= 0.0 || dst[3] <= 0.0 {
        return cover;
    }
    let quad = [dst[0], dst[1], dst[0] + dst[2], dst[1] + dst[3]];
    let mut rects: Vec<[f32; 4]> = Vec::new();
    if opaque {
        rects.push(quad);
    } else if let Some(regions) = opaque_regions {
        let (sx, sy) = (
            dst[2] / view_size.w.max(1) as f32,
            dst[3] / view_size.h.max(1) as f32,
        );
        // Filtering reaches a texel's footprint, plus a pixel.
        let texels_x = (uv.x[0] * texture.0 as f32)
            .abs()
            .max((uv.x[1] * texture.1 as f32).abs());
        let texels_y = (uv.y[0] * texture.0 as f32)
            .abs()
            .max((uv.y[1] * texture.1 as f32).abs());
        let shrink_x = (dst[2] / texels_x.max(1.0)).max(1.0) + 1.0;
        let shrink_y = (dst[3] / texels_y.max(1.0)).max(1.0) + 1.0;
        let mut largest: Vec<_> = regions.iter().collect();
        largest.sort_by_key(|r| std::cmp::Reverse(i64::from(r.size.w) * i64::from(r.size.h)));
        for r in largest.into_iter().take(2) {
            let x0 = dst[0] + r.loc.x as f32 * sx + shrink_x;
            let y0 = dst[1] + r.loc.y as f32 * sy + shrink_y;
            let x1 = dst[0] + (r.loc.x + r.size.w) as f32 * sx - shrink_x;
            let y1 = dst[1] + (r.loc.y + r.size.h) as f32 * sy - shrink_y;
            rects.push([
                x0.max(quad[0]),
                y0.max(quad[1]),
                x1.min(quad[2]),
                y1.min(quad[3]),
            ]);
        }
    }
    let clip_rects: Vec<[f32; 4]> = match clip {
        None => vec![quad],
        Some(c) => {
            let [x, y, w, h] = c.rect;
            let r = c.radii.iter().copied().fold(0.0f32, f32::max).max(0.0);
            if r == 0.0 {
                vec![[x, y, x + w, y + h]]
            } else {
                vec![[x + r, y, x + w - r, y + h], [x, y + r, x + w, y + h - r]]
            }
        }
    };
    let mut out = Vec::new();
    for a in &rects {
        for b in &clip_rects {
            let r = Rect::inside_bounds([
                a[0].max(b[0]),
                a[1].max(b[1]),
                a[2].min(b[2]),
                a[3].min(b[3]),
            ]);
            if !r.is_empty() {
                out.push(r);
            }
        }
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.area()));
    for (slot, r) in cover.rects.iter_mut().zip(out) {
        *slot = r;
    }
    cover
}

/// A rectangle in global logical coordinates to pixels of the working
/// image: from the output's origin, scaled, edges rounded, then moved by the
/// margin.
fn working_rect(r: [f64; 4], view: &FrameView, offset: [f64; 2]) -> [f32; 4] {
    let local = [r[0] - view.origin[0], r[1] - view.origin[1], r[2], r[3]];
    let [x, y, w, h] = physical_rect(local, view.scale);
    [x + offset[0] as f32, y + offset[1] as f32, w, h]
}

/// A rectangle in logical coordinates (from the output's origin) to output
/// pixels, with each edge rounded to the nearest pixel (exact at integer
/// scales).
fn physical_rect(r: [f64; 4], scale: f64) -> [f32; 4] {
    let x0 = (r[0] * scale).round();
    let y0 = (r[1] * scale).round();
    let x1 = ((r[0] + r[2]) * scale).round();
    let y1 = ((r[1] + r[3]) * scale).round();
    [x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32]
}

/// Which texture coordinates a surface's corners show: the viewport's
/// source rectangle (surface coordinates, smithay's `SurfaceView::src`),
/// through the buffer transform, upside down for `Y_INVERT` buffers.
pub(crate) fn surface_uv(
    src: smithay::utils::Rectangle<f64, smithay::utils::Logical>,
    buffer_size: smithay::utils::Size<i32, smithay::utils::Logical>,
    transform: smithay::utils::Transform,
    y_inverted: bool,
) -> UvMap {
    let (bw, bh) = (f64::from(buffer_size.w), f64::from(buffer_size.h));
    let map = |x: f64, y: f64| {
        let [u, v] = crate::protocol::surface::surface_to_buffer_uv(transform, [x / bw, y / bh]);
        // Rows are stored bottom to top: walk v the other way.
        [u, if y_inverted { 1.0 - v } else { v }]
    };
    let (x, y, w, h) = (src.loc.x, src.loc.y, src.size.w, src.size.h);
    let origin = map(x, y);
    let across = map(x + w, y);
    let down = map(x, y + h);
    UvMap {
        origin: [origin[0] as f32, origin[1] as f32],
        x: [
            (across[0] - origin[0]) as f32,
            (across[1] - origin[1]) as f32,
        ],
        y: [(down[0] - origin[0]) as f32, (down[1] - origin[1]) as f32],
    }
}

/// The cursor as the present pass lays it over a frame of `view` (whose
/// working image has `offset` pixels of margin): its edges on whole pixels
/// as a composed quad's are.
pub fn present_cursor(
    cursor: &crate::cursor::CursorDraw,
    view: &FrameView,
    offset: [f64; 2],
) -> PresentCursor {
    let [x, y, w, h] = working_rect(cursor.dst, view, offset);
    PresentCursor {
        texture: cursor.bind_group.clone(),
        rect: [x, y, x + w, y + h],
        uv: cursor.uv,
    }
}

/// The texture coordinates of the part `crop` (pixels) of a quad drawn at
/// `dst` whose corners show `uv`: the same affine map, so every pixel of
/// the part samples what it samples in the whole quad.
fn crop_uv(uv: &UvMap, dst: [f32; 4], crop: [f32; 4]) -> UvMap {
    let fx0 = (crop[0] - dst[0]) / dst[2];
    let fy0 = (crop[1] - dst[1]) / dst[3];
    let fw = crop[2] / dst[2];
    let fh = crop[3] / dst[3];
    UvMap {
        origin: [
            uv.origin[0] + fx0 * uv.x[0] + fy0 * uv.y[0],
            uv.origin[1] + fx0 * uv.x[1] + fy0 * uv.y[1],
        ],
        x: [uv.x[0] * fw, uv.x[1] * fw],
        y: [uv.y[0] * fh, uv.y[1] * fh],
    }
}

/// Cuts `cursor` to `inside` (both global logical x, y, width, height):
/// the part outside is not drawn, and what is left shows the same pixels
/// it showed in the whole. False when nothing is left. While the keyboard
/// band is drawn the cursor is cut to the output inside the band, so that
/// no cursor, limen's or a client's, ever covers it (`input::exclusive`).
pub fn crop_cursor(cursor: &mut crate::cursor::CursorDraw, inside: [f64; 4]) -> bool {
    let [x, y, w, h] = cursor.dst;
    let x0 = x.max(inside[0]);
    let y0 = y.max(inside[1]);
    let x1 = (x + w).min(inside[0] + inside[2]);
    let y1 = (y + h).min(inside[1] + inside[3]);
    if x1 <= x0 || y1 <= y0 || w <= 0.0 || h <= 0.0 {
        return false;
    }
    if [x0, y0, x1 - x0, y1 - y0] == cursor.dst {
        return true;
    }
    cursor.uv = crop_uv(
        &cursor.uv,
        [x as f32, y as f32, w as f32, h as f32],
        [x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32],
    );
    cursor.dst = [x0, y0, x1 - x0, y1 - y0];
    true
}

/// The whole pixels a cursor rectangle (x0, y0, x1, y1) touches.
fn pixel_rect(r: [f32; 4]) -> [i32; 4] {
    [
        r[0].floor() as i32,
        r[1].floor() as i32,
        r[2].ceil() as i32,
        r[3].ceil() as i32,
    ]
}

/// A client's cursor surface as the present pass draws it: its buffer
/// imported like any surface's (and kept in the same slot), at `dst`
/// (global logical coordinates). Its subsurfaces are not drawn.
pub fn import_cursor_surface(
    renderer: &Renderer,
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    origin: smithay::utils::Point<i32, smithay::utils::Logical>,
) -> Option<crate::cursor::CursorDraw> {
    let scene = SceneSurface {
        surface: surface.clone(),
        dst: [0.0; 4],
        logical_size: [0.0; 2],
        opacity: 1.0,
        clip: None,
        owner: crate::scene::Owner::Cursor,
        bounds: None,
        fx: None,
    };
    let size = crate::scene::tree::surface_size(surface);
    if size.w <= 0 || size.h <= 0 {
        return None;
    }
    let scene = SceneSurface {
        dst: [
            f64::from(origin.x),
            f64::from(origin.y),
            f64::from(size.w),
            f64::from(size.h),
        ],
        logical_size: [f64::from(size.w), f64::from(size.h)],
        ..scene
    };
    let importer = importer(renderer);
    let prepared = prepare_surface(
        &importer,
        &scene,
        SurfaceKey::Cursor(0),
        None,
        &FrameView::plain(1.0),
        [0.0, 0.0],
        &material::GlassContext::plain(false),
    )?;
    Some(crate::cursor::CursorDraw {
        bind_group: prepared.bind_group,
        dst: scene.dst,
        contents: prepared.drawn.contents,
        uv: prepared.drawn.uv,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::{Rectangle, Size, Transform};

    #[test]
    fn edges_round_to_pixels() {
        assert_eq!(
            physical_rect([10.0, 20.0, 30.0, 40.0], 1.0),
            [10.0, 20.0, 30.0, 40.0]
        );
        assert_eq!(
            physical_rect([10.0, 20.0, 30.0, 40.0], 2.0),
            [20.0, 40.0, 60.0, 80.0]
        );
        // 1.5: 15, 30 to 60, 90.
        assert_eq!(
            physical_rect([10.0, 20.0, 30.0, 40.0], 1.5),
            [15.0, 30.0, 45.0, 60.0]
        );
        // 1.25: 12.5 rounds to 13 (half away from zero), 50 to 50.
        assert_eq!(
            physical_rect([10.0, 0.0, 30.0, 8.0], 1.25),
            [13.0, 0.0, 37.0, 10.0]
        );
    }

    #[test]
    fn crops_and_transforms_pick_texture_coordinates() {
        let size = Size::from((100, 50));
        let whole = Rectangle::new((0.0, 0.0).into(), (100.0, 50.0).into());
        assert_eq!(
            surface_uv(whole, size, Transform::Normal, false),
            UvMap::rect([0.0, 0.0, 1.0, 1.0])
        );
        let crop = Rectangle::new((25.0, 10.0).into(), (50.0, 25.0).into());
        assert_eq!(
            surface_uv(crop, size, Transform::Normal, false),
            UvMap::rect([0.25, 0.2, 0.5, 0.5])
        );
        assert_eq!(
            surface_uv(whole, size, Transform::Normal, true),
            UvMap {
                origin: [0.0, 1.0],
                x: [1.0, 0.0],
                y: [0.0, -1.0],
            }
        );
        // 90: across the surface walks down the buffer, down the surface
        // walks right to left.
        assert_eq!(
            surface_uv(whole, size, Transform::_90, false),
            UvMap {
                origin: [1.0, 0.0],
                x: [0.0, 1.0],
                y: [-1.0, 0.0],
            }
        );
    }
}
