//! `limen_materials_v1` (glass under surfaces) and `ext-background-effect-v1`
//! (blur behind third-party surfaces), both drawn by the material pass.
//!
//! Region state is double-buffered through smithay's cached surface state:
//! requests change the *pending* [`SurfaceMaterials`] of the wl_surface, and
//! smithay moves it to the current state on `wl_surface.commit` (for a
//! synchronized subsurface, when the cached state is applied with the
//! parent). The renderer reads only the current state. Pending state is a
//! full copy of the list, so a commit without changes keeps the regions.
//!
//! Lifetimes:
//! - every live `limen_surface_materials_v1` is recorded in the surface's
//!   data map ([`MaterialsOwner`]), which gives the `already_exists` check;
//! - region objects hold their parent materials object; when it is destroyed
//!   they become inert, and so do both when the wl_surface goes away (the
//!   surface's state, regions included, goes with it).
//!
//! Groups (version 4) are a membership kept on each region
//! ([`MaterialRegion::group`]), double-buffered like the rest; the group
//! objects only hand out ids and check that a region joins a group of its
//! own materials object. The renderer turns the members into one piece of
//! glass (`render::passes::material`).
//!
//! Material shaders (version 5, limen-protocols `docs/material-shaders.md`,
//! limen's `docs/material-shaders.md`): `create_shader` reads a client's
//! WGSL from a file descriptor, checks and wraps it
//! (`render::effects::material`) and makes its pipeline
//! (`MaterialPass::set_program`), all before it answers `ready` or
//! `failed`. Sandboxed clients are refused (`security::may_see`, as for
//! the privileged globals). A region's shader is its id
//! ([`MaterialRegion::shader`]), double-buffered like the rest; the shader
//! objects are kept in [`MaterialsState`] with their client, and a shader
//! switched off (the frame-time watchdog, a new device) answers `failed`
//! once and its source stays refused for the session.
//!
//! Masks (version 7, limen-protocols `docs/materials.md`, "Masks"):
//! `create_mask` reads a client's picture of coverage from a file
//! descriptor, works out its signed distance field (`render::mask`) and
//! makes its texture (`MaterialPass::set_mask`), all before it answers
//! `ready` or `failed`. The limits ([`MAX_MASKS_PER_CLIENT`],
//! [`MAX_MASK_TEXELS_PER_CLIENT`], [`MASK_BURST`] and [`MASK_RATE`],
//! `render::mask::MAX_SIDE` and `MAX_TEXELS`) are answered `failed`, never
//! with a protocol error. A mask only shapes a region's glass, which reads
//! what any glass reads, so sandboxed clients may make them. A region's
//! mask is its id ([`MaterialRegion::mask`]), double-buffered like the
//! rest.
//!
//! High contrast is a compositor setting ([`Options::high_contrast`],
//! `--high-contrast`), switched live with [`Limen::set_high_contrast`]. In
//! it every region is filled with [`HIGH_CONTRAST_FILL`], which the
//! `contrast` event tells clients.
//!
//! [`Options::high_contrast`]: crate::state::Options::high_contrast

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use limen_protocols::materials::server::{
    limen_material_group_v1::{self, LimenMaterialGroupV1},
    limen_material_manager_v1::{self, LimenMaterialManagerV1},
    limen_material_mask_v1::{self, LimenMaterialMaskV1},
    limen_material_region_v1::{self, LimenMaterialRegionV1},
    limen_material_shader_v1::{self, LimenMaterialShaderV1},
    limen_surface_materials_v1::{self, LimenSurfaceMaterialsV1},
};
use smithay::{
    reexports::{
        wayland_protocols::ext::background_effect::v1::server::{
            ext_background_effect_manager_v1::{self, ExtBackgroundEffectManagerV1},
            ext_background_effect_surface_v1::{self, ExtBackgroundEffectSurfaceV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::{ClientId, GlobalId},
            protocol::{wl_region::WlRegion, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Rectangle},
    wayland::compositor::{
        Cacheable, RectangleKind, RegionAttributes, get_region_attributes, with_states,
    },
};

use crate::Limen;

/// The colour every region is filled with in high contrast: dark grey,
/// sRGB `#202020`, opaque.
pub const HIGH_CONTRAST_FILL: [u8; 3] = [0x20, 0x20, 0x20];

/// The largest blur σ a region gets, in logical pixels; larger values are
/// clamped to it (`set_blur`).
pub const MAX_BLUR: f64 = 64.0;

/// The largest fillet of a group member, in logical pixels; larger values
/// are clamped to it (`set_group`).
pub const MAX_FILLET: f64 = 64.0;

/// The most members drawn as one group; later members in drawing order are
/// drawn as regions of their own (`limen_material_group_v1`).
pub const MAX_GROUP_MEMBERS: usize = 8;

/// The largest backdrop saturation a region gets; larger values are clamped
/// to it (`set_saturation`).
pub const MAX_SATURATION: f64 = 2.0;

/// The most live material shaders one client may have; the next is
/// answered `failed`.
pub const MAX_SHADERS_PER_CLIENT: usize = 16;

/// The most live masks one client may have; the next is answered
/// `failed`.
pub const MAX_MASKS_PER_CLIENT: usize = 32;

/// The most texels of all live masks of one client together.
pub const MAX_MASK_TEXELS_PER_CLIENT: u64 = 4 << 20;

/// Masks a client may make at once ...
pub const MASK_BURST: f64 = 16.0;

/// ... and then a second, on average: a clock's digits change once a
/// minute, letters typed a few times a second.
pub const MASK_RATE: f64 = 8.0;

/// A shader's parameters: `vec4<f32>` slots of a region.
pub const PARAMETERS: usize = limen_protocols::materials::shader::PARAMETERS_V6;

/// A rounded rectangle in surface-local logical coordinates, fractional
/// (`wl_fixed`). Radii are as the client sent them; the renderer clamps
/// them to fit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoundedRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// Top left, top right, bottom right, bottom left.
    pub radii: [f64; 4],
}

/// A colour as the protocol sends it: sRGB-encoded channels and straight
/// alpha, each as a fraction from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Tint {
    pub rgba: [f64; 4],
    pub amount: f64,
}

/// One region of a surface, with its material.
#[derive(Debug, Clone, PartialEq)]
pub struct MaterialRegion {
    /// Identifies the region object; unique for the life of the compositor.
    pub id: u64,
    /// `None` until `set_rounded_rect`: draws nothing.
    pub shape: Option<RoundedRect>,
    /// 0..1, multiplied with the node's opacity.
    pub opacity: f64,
    /// Gaussian standard deviation, logical pixels, as sent (the renderer
    /// clamps it to [`MAX_BLUR`]).
    pub blur: f64,
    /// Largest displacement and band width, logical pixels.
    pub refraction: (f64, f64),
    pub frost: f64,
    pub tint: Tint,
    /// Intensity (0..1) and width in logical pixels.
    pub rim_light: (f64, f64),
    /// The backdrop's saturation (0.., the renderer clamps it to
    /// [`MAX_SATURATION`]) and vibrance (0..1); version 3.
    pub saturation: (f64, f64),
    /// The backdrop's luminance floor and ceiling: grey levels, sRGB-encoded,
    /// as fractions from 0 to 1 (the protocol's 32-bit values); version 3.
    pub luminance_range: (f64, f64),
    /// The group it is a member of (version 4), by the group's id.
    pub group: Option<u64>,
    /// The width of the smooth union with the members before it, logical
    /// pixels, as sent (the renderer clamps it to [`MAX_FILLET`]).
    pub fillet: f64,
    /// The client's shader it is drawn with (version 5), by its id; `None`
    /// is the built-in material.
    pub shader: Option<u64>,
    /// The shader's parameters: linear light and premultiplied alpha for
    /// colours (version 5; 128 of them settable below version 6).
    pub params: [[f32; 4]; PARAMETERS],
    /// The version of its `limen_material_region_v1` (0: not a client's).
    pub version: u32,
    /// The mask it is drawn in the shape of (version 7), by its id.
    pub mask: Option<u64>,
}

impl MaterialRegion {
    /// The glass of a window's blur behind it (`scene::fx`): a rounded
    /// rectangle in the surface's logical pixels, blurred by `sigma`, the
    /// backdrop's saturation, a tint (sRGB rgb and amount). Not a client's
    /// region: id 0.
    pub fn window_blur(
        rect: [f64; 4],
        radii: [f64; 4],
        sigma: f64,
        tint: [f64; 4],
        saturation: f64,
    ) -> Self {
        let mut region = Self::new(0);
        region.shape = Some(RoundedRect {
            x: rect[0],
            y: rect[1],
            width: rect[2],
            height: rect[3],
            radii,
        });
        region.blur = sigma;
        region.tint = Tint {
            rgba: [tint[0], tint[1], tint[2], 1.0],
            amount: tint[3],
        };
        region.saturation = (saturation, 0.0);
        region
    }

    fn new(id: u64) -> Self {
        Self {
            id,
            shape: None,
            opacity: 1.0,
            blur: 0.0,
            refraction: (0.0, 0.0),
            frost: 0.0,
            tint: Tint::default(),
            rim_light: (0.0, 0.0),
            saturation: (1.0, 0.0),
            luminance_range: (0.0, 1.0),
            group: None,
            fillet: 0.0,
            shader: None,
            params: [[0.0; 4]; PARAMETERS],
            version: 0,
            mask: None,
        }
    }
}

/// The double-buffered material state of one wl_surface: its regions,
/// bottom to top.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SurfaceMaterials {
    pub regions: Vec<MaterialRegion>,
}

impl Cacheable for SurfaceMaterials {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        // Pending keeps its contents: it is the base for the next changes.
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// The double-buffered `ext_background_effect_surface_v1` blur region of one
/// wl_surface, as non-overlapping rectangles in surface-local coordinates.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SurfaceBackgroundEffect {
    pub blur: Vec<Rectangle<i32, Logical>>,
}

impl Cacheable for SurfaceBackgroundEffect {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// The current (committed) regions of `surface`, bottom to top. Empty for
/// a surface that never had materials.
pub fn current_regions(surface: &WlSurface) -> Vec<MaterialRegion> {
    with_states(surface, |states| {
        if !states.cached_state.has::<SurfaceMaterials>() {
            return Vec::new();
        }
        states
            .cached_state
            .get::<SurfaceMaterials>()
            .current()
            .regions
            .clone()
    })
}

/// The current `ext-background-effect` blur rectangles of `surface`.
pub fn current_background_blur(surface: &WlSurface) -> Vec<Rectangle<i32, Logical>> {
    with_states(surface, |states| {
        if !states.cached_state.has::<SurfaceBackgroundEffect>() {
            return Vec::new();
        }
        states
            .cached_state
            .get::<SurfaceBackgroundEffect>()
            .current()
            .blur
            .clone()
    })
}

/// The live materials object of a surface, if any; in the surface's data
/// map.
#[derive(Debug, Default)]
struct MaterialsOwner(Mutex<Option<Arc<MaterialsObject>>>);

/// The live background-effect object of a surface, if any.
#[derive(Debug, Default)]
struct BackgroundEffectOwner(Mutex<Option<Arc<EffectObject>>>);

/// User data of a `limen_surface_materials_v1`.
#[derive(Debug)]
pub struct MaterialsObject {
    surface: Weak<WlSurface>,
    alive: AtomicBool,
}

impl MaterialsObject {
    /// The surface, while this object and the surface both exist.
    fn surface(&self) -> Option<WlSurface> {
        if !self.alive.load(Ordering::Acquire) {
            return None;
        }
        self.surface.upgrade().ok()
    }
}

/// User data of a `limen_material_region_v1`.
#[derive(Debug)]
pub struct RegionObject {
    id: u64,
    parent: Arc<MaterialsObject>,
}

/// User data of an `ext_background_effect_surface_v1`.
#[derive(Debug)]
pub struct EffectObject {
    surface: Weak<WlSurface>,
    alive: AtomicBool,
}

/// User data of a `limen_material_group_v1`.
#[derive(Debug)]
pub struct GroupObject {
    id: u64,
    parent: Arc<MaterialsObject>,
}

/// User data of a `limen_material_shader_v1`.
#[derive(Debug)]
pub struct ShaderObject {
    id: u64,
}

/// User data of a `limen_material_mask_v1`.
#[derive(Debug)]
pub struct MaskObject {
    id: u64,
}

/// A client's mask as limen keeps it.
#[derive(Debug)]
pub struct MaskRecord {
    pub client: ClientId,
    resource: LimenMaterialMaskV1,
    /// Its texels, counted against its client's limit.
    pub texels: u64,
    /// It was answered `ready` and is drawn.
    pub ready: bool,
}

static NEXT_MASK_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_REGION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_GROUP_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SHADER_ID: AtomicU64 = AtomicU64::new(1);

/// A client's material shader as limen keeps it.
#[derive(Debug)]
pub struct ShaderRecord {
    pub client: ClientId,
    resource: LimenMaterialShaderV1,
    /// What the client called it.
    pub name: String,
    /// Its source's hash, by which a source switched off stays off.
    hash: u64,
    /// It was answered `ready` and is drawn (not switched off).
    pub ready: bool,
    /// It declares its own outline (`material_outline`): a region of
    /// version 6 draws nothing while it is not used.
    pub outline: bool,
}

/// What an output's last frame showed of client shaders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShaderShown {
    /// An animated shader that is not paced: a frame each refresh.
    pub animated: bool,
    pub pointer: bool,
    /// The paced ones drawn (version 6): a frame at each step of their
    /// time.
    pub paced: Vec<u64>,
}

/// The globals and the compositor-side switches of both protocols.
#[derive(Debug)]
pub struct MaterialsState {
    /// The manager at version 5 (material shaders) and at version 4 (none):
    /// a client sees the one `[render] material_shaders` says when its
    /// registry is made ([`ManagerGlobal`]).
    _manager_global: GlobalId,
    _manager_global_without_shaders: GlobalId,
    /// Whether clients' material shaders are allowed (`limen.toml`
    /// `[render] material_shaders`, default on).
    shaders_allowed: bool,
    _background_effect_global: GlobalId,
    managers: Vec<LimenMaterialManagerV1>,
    effect_managers: Vec<ExtBackgroundEffectManagerV1>,
    high_contrast: bool,
    /// Live material shader objects, by id.
    pub shaders: std::collections::HashMap<u64, ShaderRecord>,
    /// Sources switched off this session (their hash) and why: making one
    /// again is answered with that at once.
    tripped: std::collections::HashMap<u64, String>,
    /// Sources whose error was reported (log and status file) already.
    reported: std::collections::HashSet<u64>,
    /// Shader errors reported so far.
    pub shader_errors: u64,
    /// Shaders switched off by the watchdog so far.
    pub shaders_switched_off: u64,
    /// What each output's last frame showed of client shaders.
    pub shown: std::collections::HashMap<String, ShaderShown>,
    /// The client shaders the last frame drew (suspects if the device is
    /// lost before the next).
    pub last_drawn: Vec<u64>,
    /// How many device losses each source (by hash) was drawn in: the
    /// second switches it off.
    loss_strikes: std::collections::HashMap<u64, u32>,
    /// The pointer as client shaders see it ([`POINTER_RATE`]), and when
    /// it last moved for them.
    pub pointer_seen: Option<[f64; 2]>,
    pub pointer_seen_at: Option<std::time::Instant>,
    /// The timer that shows them the latest position at the end of the
    /// period.
    pub pointer_timer: Option<calloop::RegistrationToken>,
    /// Live masks (version 7), by id.
    pub masks: std::collections::HashMap<u64, MaskRecord>,
    /// Each client's allowance of masks to make ([`MASK_BURST`],
    /// [`MASK_RATE`]): how many, as of when.
    mask_allowance: std::collections::HashMap<ClientId, (f64, std::time::Instant)>,
}

/// The most frames a second an animated client shader (one that reads
/// the time without a pace of its own) is drawn when nothing else moves:
/// on a faster monitor, its rate divided by the smallest whole number that
/// brings it to at most this ([`shader_step`]), so frames stay in step
/// with it (240 Hz: 60; 144 Hz: 72; 60 and 75 Hz: every frame). A glass
/// the size of a screen whose shine drifts is a whole frame of shading,
/// capture and blur each time.
pub const SHADER_RATE: f64 = 75.0;

/// The time between two frames of an animated client shader on a monitor
/// of `refresh_mhz` ([`SHADER_RATE`]), less half a refresh so that the
/// frame it asks for lands on the refresh it is due at; `None` when every
/// refresh may draw one.
pub fn shader_step(refresh_mhz: i32) -> Option<std::time::Duration> {
    if refresh_mhz <= 0 {
        return None;
    }
    let hz = f64::from(refresh_mhz) / 1000.0;
    let n = (hz / SHADER_RATE - 0.01).ceil();
    (n > 1.0).then(|| std::time::Duration::from_secs_f64((n - 0.5) / hz))
}

/// How often a second at most client shaders see the pointer move: a
/// shader that reads the pointer (a rim lit from where it is) is drawn
/// again, with the glass's capture behind it, each time it does, and on a
/// 240 Hz monitor with the cursor drawn into frames that was every frame
/// (a look's full-screen glass: 33 Mpx shaded a frame). Between two of
/// its steps the shaders keep the last position; the last one is always
/// shown.
pub const POINTER_RATE: f64 = 60.0;

impl MaterialsState {
    pub fn new(dh: &DisplayHandle, high_contrast: bool) -> Self {
        Self {
            _manager_global: dh.create_global::<Limen, LimenMaterialManagerV1, ManagerGlobal>(
                limen_protocols::materials::VERSION,
                ManagerGlobal { shaders: true },
            ),
            _manager_global_without_shaders: dh
                .create_global::<Limen, LimenMaterialManagerV1, ManagerGlobal>(
                    SHADER_VERSION - 1,
                    ManagerGlobal { shaders: false },
                ),
            shaders_allowed: true,
            _background_effect_global: dh
                .create_global::<Limen, ExtBackgroundEffectManagerV1, ()>(1, ()),
            managers: Vec::new(),
            effect_managers: Vec::new(),
            high_contrast,
            shaders: Default::default(),
            tripped: Default::default(),
            reported: Default::default(),
            shader_errors: 0,
            shaders_switched_off: 0,
            shown: Default::default(),
            last_drawn: Vec::new(),
            loss_strikes: Default::default(),
            pointer_seen: None,
            pointer_seen_at: None,
            pointer_timer: None,
            masks: Default::default(),
            mask_allowance: Default::default(),
        }
    }

    /// Takes one from `client`'s allowance of masks at `now`, if it has
    /// one left.
    fn take_mask_allowance(&mut self, client: ClientId, now: std::time::Instant) -> bool {
        self.mask_allowance
            .retain(|_, (left, at)| *left < MASK_BURST || now.duration_since(*at).as_secs() < 60);
        let (left, at) = self
            .mask_allowance
            .entry(client)
            .or_insert((MASK_BURST, now));
        *left = (*left + now.duration_since(*at).as_secs_f64() * MASK_RATE).min(MASK_BURST);
        *at = now;
        if *left < 1.0 {
            return false;
        }
        *left -= 1.0;
        true
    }

    /// Whether a client shader that reads the pointer is on an output.
    pub fn pointer_shown(&self) -> bool {
        self.shown.values().any(|s| s.pointer)
    }

    /// Whether an animated client shader was drawn by an output's last
    /// frame.
    pub fn animated_shown(&self) -> bool {
        self.shown.values().any(|s| s.animated)
    }

    /// Whether a paced client shader (version 6) was drawn by an output's
    /// last frame.
    pub fn paced_shown(&self) -> bool {
        self.shown.values().any(|s| !s.paced.is_empty())
    }

    /// When the time of a paced shader (version 6) that `output`'s last
    /// drawn frame showed next moves, after `now` (the backend's clock):
    /// none if it showed none, or with reduced motion (the time stands).
    pub fn next_pace_step(
        &self,
        output: &str,
        programs: &std::collections::HashMap<u64, crate::render::passes::material::ProgramInfo>,
        now: std::time::Duration,
        reduced_motion: bool,
    ) -> Option<std::time::Duration> {
        if reduced_motion {
            return None;
        }
        self.shown
            .get(output)?
            .paced
            .iter()
            .filter_map(|id| programs.get(id)?.next_step(now))
            .min()
    }

    pub fn high_contrast(&self) -> bool {
        self.high_contrast
    }

    fn contrast(&self) -> limen_material_manager_v1::Contrast {
        if self.high_contrast {
            limen_material_manager_v1::Contrast::High
        } else {
            limen_material_manager_v1::Contrast::Normal
        }
    }

    /// Sends the contrast mode and the fill colour to one manager.
    fn send_contrast(&self, manager: &LimenMaterialManagerV1) {
        let [r, g, b] = HIGH_CONTRAST_FILL.map(|c| u32::from(c) * 0x0101_0101);
        manager.contrast(self.contrast(), r, g, b);
    }

    /// In high contrast, blur behind third-party surfaces is withdrawn (the
    /// protocol's way of saying the effect is not applied).
    fn effect_capabilities(&self) -> ext_background_effect_manager_v1::Capability {
        if self.high_contrast {
            ext_background_effect_manager_v1::Capability::empty()
        } else {
            ext_background_effect_manager_v1::Capability::Blur
        }
    }
}

impl Limen {
    /// Switches high-contrast mode: materials become opaque fills, the
    /// backdrop blur stops, and every client hears about it. The settings
    /// code calls this when the setting changes.
    pub fn set_high_contrast(&mut self, on: bool) {
        if self.materials.high_contrast == on {
            return;
        }
        self.materials.high_contrast = on;
        self.renderer.material.high_contrast = on;
        self.materials.managers.retain(|m| m.is_alive());
        for manager in &self.materials.managers {
            self.materials.send_contrast(manager);
        }
        let capabilities = self.materials.effect_capabilities();
        self.materials.effect_managers.retain(|m| m.is_alive());
        for manager in &self.materials.effect_managers {
            manager.capabilities(capabilities);
        }
        tracing::info!(high_contrast = on, "contrast mode changed");
        self.mark_changed();
    }

    pub fn high_contrast(&self) -> bool {
        self.materials.high_contrast
    }
}

/// Runs `f` on the pending region `id` of `surface`, if it is still there.
fn with_pending_region(surface: &WlSurface, id: u64, f: impl FnOnce(&mut MaterialRegion)) {
    with_states(surface, |states| {
        let mut cached = states.cached_state.get::<SurfaceMaterials>();
        if let Some(region) = cached.pending().regions.iter_mut().find(|r| r.id == id) {
            f(region);
        }
    });
}

fn release_materials_object(object: &MaterialsObject) {
    if !object.alive.swap(false, Ordering::AcqRel) {
        return;
    }
    let Ok(surface) = object.surface.upgrade() else {
        return;
    };
    with_states(&surface, |states| {
        states
            .cached_state
            .get::<SurfaceMaterials>()
            .pending()
            .regions
            .clear();
        if let Some(owner) = states.data_map.get::<MaterialsOwner>() {
            let mut owner = owner.0.lock().unwrap();
            if owner
                .as_ref()
                .is_some_and(|o| std::ptr::eq(Arc::as_ptr(o), object))
            {
                *owner = None;
            }
        }
    });
}

fn release_effect_object(object: &EffectObject) {
    if !object.alive.swap(false, Ordering::AcqRel) {
        return;
    }
    let Ok(surface) = object.surface.upgrade() else {
        return;
    };
    with_states(&surface, |states| {
        states
            .cached_state
            .get::<SurfaceBackgroundEffect>()
            .pending()
            .blur
            .clear();
        if let Some(owner) = states.data_map.get::<BackgroundEffectOwner>() {
            let mut owner = owner.0.lock().unwrap();
            if owner
                .as_ref()
                .is_some_and(|o| std::ptr::eq(Arc::as_ptr(o), object))
            {
                *owner = None;
            }
        }
    });
}

/// Why a shader is refused while they are forbidden.
const SHADERS_OFF: &str = "material shaders are turned off in this compositor (limen.toml: [render] material_shaders = false); the regions are drawn with the built-in glass";

/// The version in which `limen_material_manager_v1` has material shaders
/// (`create_shader`).
const SHADER_VERSION: u32 = 5;

/// Which of the two manager globals this is: with material shaders
/// (version 5) or without (version 4). A client sees the one that matched
/// `[render] material_shaders` when it connected, for its whole life
/// (`ClientState::material_shaders`: a global it was told of stays one it
/// may bind), so a client that looks at the version never tries a shader
/// limen would refuse; one that connected while they were allowed is
/// answered `failed` after they are forbidden.
#[derive(Debug)]
pub struct ManagerGlobal {
    shaders: bool,
}

impl GlobalDispatch<LimenMaterialManagerV1, ManagerGlobal> for Limen {
    fn bind(
        state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<LimenMaterialManagerV1>,
        _data: &ManagerGlobal,
        init: &mut DataInit<'_, Self>,
    ) {
        let manager = init.init(resource, ());
        // Version 2: the optional features, the window manager's bits,
        // before the contrast (a client of version 1 hears none).
        if manager.version() >= 2 {
            let bits = crate::protocol::wm::CAPABILITIES.bits();
            manager.capabilities(limen_material_manager_v1::Capabilities::from_bits_truncate(
                bits,
            ));
        }
        state.materials.send_contrast(&manager);
        state.materials.managers.push(manager);
    }

    fn can_view(client: Client, global: &ManagerGlobal) -> bool {
        let shown = client
            .get_data::<crate::state::ClientState>()
            .and_then(|data| data.material_shaders)
            .unwrap_or(true);
        global.shaders == shown
    }
}

impl Dispatch<LimenMaterialManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        manager: &LimenMaterialManagerV1,
        request: limen_material_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            limen_material_manager_v1::Request::GetSurfaceMaterials { id, surface } => {
                let object = Arc::new(MaterialsObject {
                    surface: surface.downgrade(),
                    alive: AtomicBool::new(true),
                });
                let taken = with_states(&surface, |states| {
                    states
                        .data_map
                        .insert_if_missing_threadsafe(MaterialsOwner::default);
                    let mut owner = states
                        .data_map
                        .get::<MaterialsOwner>()
                        .unwrap()
                        .0
                        .lock()
                        .unwrap();
                    if owner.is_some() {
                        return true;
                    }
                    *owner = Some(object.clone());
                    // Make sure the state exists, so that commits carry it.
                    drop(states.cached_state.get::<SurfaceMaterials>());
                    false
                });
                if taken {
                    object.alive.store(false, Ordering::Release);
                    init.init(id, object);
                    manager.post_error(
                        limen_material_manager_v1::Error::AlreadyExists,
                        "the surface already has a limen_surface_materials_v1 object",
                    );
                    return;
                }
                init.init(id, object);
            }
            limen_material_manager_v1::Request::CreateShader {
                id,
                name,
                source,
                size,
                flags,
            } => {
                let shader_id = NEXT_SHADER_ID.fetch_add(1, Ordering::Relaxed);
                let resource = init.init(id, ShaderObject { id: shader_id });
                let flags = flags.into_result().map_or(0, |f| f.bits());
                state
                    .create_material_shader(client, resource, shader_id, name, source, size, flags);
            }
            limen_material_manager_v1::Request::CreateMask {
                id,
                source,
                width,
                height,
                stride,
                softness,
            } => {
                let mask_id = NEXT_MASK_ID.fetch_add(1, Ordering::Relaxed);
                let resource = init.init(id, MaskObject { id: mask_id });
                let picture = MaskPicture {
                    width,
                    height,
                    stride,
                    softness: softness as f32,
                };
                state.create_mask(client, resource, mask_id, source, picture);
            }
            limen_material_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        resource: &LimenMaterialManagerV1,
        _data: &(),
    ) {
        state.materials.managers.retain(|m| m != resource);
    }
}

impl Dispatch<LimenSurfaceMaterialsV1, Arc<MaterialsObject>> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &LimenSurfaceMaterialsV1,
        request: limen_surface_materials_v1::Request,
        data: &Arc<MaterialsObject>,
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            limen_surface_materials_v1::Request::GetRegion { id } => {
                let region_id = NEXT_REGION_ID.fetch_add(1, Ordering::Relaxed);
                let region = init.init(
                    id,
                    RegionObject {
                        id: region_id,
                        parent: data.clone(),
                    },
                );
                if let Some(surface) = data.surface() {
                    with_states(&surface, |states| {
                        states
                            .cached_state
                            .get::<SurfaceMaterials>()
                            .pending()
                            .regions
                            .push(MaterialRegion {
                                version: region.version(),
                                ..MaterialRegion::new(region_id)
                            });
                    });
                }
            }
            limen_surface_materials_v1::Request::GetGroup { id } => {
                init.init(
                    id,
                    GroupObject {
                        id: NEXT_GROUP_ID.fetch_add(1, Ordering::Relaxed),
                        parent: data.clone(),
                    },
                );
            }
            limen_surface_materials_v1::Request::Destroy => release_materials_object(data),
            _ => {}
        }
    }

    fn destroyed(
        _state: &mut Self,
        _client: ClientId,
        _resource: &LimenSurfaceMaterialsV1,
        data: &Arc<MaterialsObject>,
    ) {
        release_materials_object(data);
    }
}

impl Dispatch<LimenMaterialRegionV1, RegionObject> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        region: &LimenMaterialRegionV1,
        request: limen_material_region_v1::Request,
        data: &RegionObject,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Self>,
    ) {
        use limen_material_region_v1::{Error, Request};

        // Validation comes first: a bad value is an error even on an inert
        // object, as the protocol states it per request.
        let invalid = |what: &str| {
            region.post_error(Error::InvalidValue, format!("{what} is out of range"));
        };
        let unit = |v: f64| (0.0..=1.0).contains(&v);
        match &request {
            Request::SetRoundedRect {
                width,
                height,
                radius_top_left,
                radius_top_right,
                radius_bottom_right,
                radius_bottom_left,
                ..
            } => {
                let radii = [
                    *radius_top_left,
                    *radius_top_right,
                    *radius_bottom_right,
                    *radius_bottom_left,
                ];
                if !(*width >= 0.0 && *height >= 0.0)
                    || radii.iter().any(|r| r.is_nan() || *r < 0.0)
                {
                    region.post_error(
                        Error::InvalidShape,
                        "a negative width, height or corner radius",
                    );
                    return;
                }
            }
            Request::SetOpacity { opacity } if !unit(*opacity) => {
                return invalid("the region opacity");
            }
            Request::SetBlur { radius } if *radius < 0.0 => return invalid("the blur radius"),
            Request::SetRefraction { depth, width } if *depth < 0.0 || *width < 0.0 => {
                return invalid("the refraction depth or width");
            }
            Request::SetFrost { amount } if !unit(*amount) => return invalid("the frost amount"),
            Request::SetTint { amount, .. } if !unit(*amount) => {
                return invalid("the tint amount");
            }
            Request::SetRimLight { intensity, width } if !unit(*intensity) || *width < 0.0 => {
                return invalid("the rim light intensity or width");
            }
            Request::SetSaturation {
                saturation,
                vibrance,
            } if *saturation < 0.0 || !unit(*vibrance) => {
                return invalid("the saturation or vibrance");
            }
            Request::SetGroup { fillet, .. } if *fillet < 0.0 => {
                return invalid("the fillet");
            }
            Request::SetParameter { index, .. } | Request::SetParameterColour { index, .. }
                if *index as usize
                    >= limen_protocols::materials::shader::parameters(region.version()) =>
            {
                let has = limen_protocols::materials::shader::parameters(region.version());
                region.post_error(
                    Error::InvalidParameter,
                    format!(
                        "parameter {index}: a region of version {} has {has}, 0 to {}",
                        region.version(),
                        has.saturating_sub(1)
                    ),
                );
                return;
            }
            Request::SetParameter { x, y, z, w, .. }
                if [x, y, z, w]
                    .iter()
                    .any(|v| !f32::from_bits(**v).is_finite()) =>
            {
                return invalid("a parameter that is not finite");
            }
            Request::SetGroup {
                group: Some(group), ..
            } => {
                let same = group
                    .data::<GroupObject>()
                    .is_some_and(|g| Arc::ptr_eq(&g.parent, &data.parent));
                if !same {
                    region.post_error(
                        Error::InvalidGroup,
                        "the group was made by another limen_surface_materials_v1",
                    );
                    return;
                }
            }
            _ => {}
        }

        let Some(surface) = data.parent.surface() else {
            return;
        };
        let channel = |c: u32| f64::from(c) / f64::from(u32::MAX);
        match request {
            Request::SetRoundedRect {
                x,
                y,
                width,
                height,
                radius_top_left,
                radius_top_right,
                radius_bottom_right,
                radius_bottom_left,
            } => with_pending_region(&surface, data.id, |r| {
                r.shape = Some(RoundedRect {
                    x,
                    y,
                    width,
                    height,
                    radii: [
                        radius_top_left,
                        radius_top_right,
                        radius_bottom_right,
                        radius_bottom_left,
                    ],
                });
            }),
            Request::SetOpacity { opacity } => {
                with_pending_region(&surface, data.id, |r| r.opacity = opacity);
            }
            Request::SetBlur { radius } => with_pending_region(&surface, data.id, |r| {
                r.blur = radius;
            }),
            Request::SetRefraction { depth, width } => {
                with_pending_region(&surface, data.id, |r| r.refraction = (depth, width));
            }
            Request::SetFrost { amount } => {
                with_pending_region(&surface, data.id, |r| r.frost = amount);
            }
            Request::SetTint {
                red,
                green,
                blue,
                alpha,
                amount,
            } => with_pending_region(&surface, data.id, |r| {
                r.tint = Tint {
                    rgba: [channel(red), channel(green), channel(blue), channel(alpha)],
                    amount,
                };
            }),
            Request::SetRimLight { intensity, width } => {
                with_pending_region(&surface, data.id, |r| r.rim_light = (intensity, width));
            }
            Request::SetSaturation {
                saturation,
                vibrance,
            } => with_pending_region(&surface, data.id, |r| {
                r.saturation = (saturation, vibrance);
            }),
            Request::SetLuminanceRange { floor, ceiling } => {
                with_pending_region(&surface, data.id, |r| {
                    r.luminance_range = (channel(floor), channel(ceiling));
                });
            }
            Request::SetGroup { group, fillet } => {
                let group = group.and_then(|g| g.data::<GroupObject>().map(|g| g.id));
                with_pending_region(&surface, data.id, |r| {
                    r.group = group;
                    r.fillet = fillet;
                });
            }
            Request::SetShader { shader } => {
                let shader = shader.and_then(|s| s.data::<ShaderObject>().map(|s| s.id));
                with_pending_region(&surface, data.id, |r| r.shader = shader);
            }
            Request::SetMask { mask } => {
                let mask = mask.and_then(|m| m.data::<MaskObject>().map(|m| m.id));
                with_pending_region(&surface, data.id, |r| r.mask = mask);
            }
            Request::SetParameter { index, x, y, z, w } => {
                let v = [x, y, z, w].map(f32::from_bits);
                with_pending_region(&surface, data.id, |r| r.params[index as usize] = v);
            }
            Request::SetParameterColour {
                index,
                red,
                green,
                blue,
                alpha,
            } => {
                // Linear light, premultiplied: what the shader works in.
                let a = channel(alpha) as f32;
                let v = [red, green, blue]
                    .map(|c| crate::render::color::srgb_to_linear(channel(c) as f32) * a);
                with_pending_region(&surface, data.id, |r| {
                    r.params[index as usize] = [v[0], v[1], v[2], a];
                });
            }
            Request::Destroy => with_states(&surface, |states| {
                states
                    .cached_state
                    .get::<SurfaceMaterials>()
                    .pending()
                    .regions
                    .retain(|r| r.id != data.id);
            }),
            _ => {}
        }
    }
}

impl Dispatch<LimenMaterialGroupV1, GroupObject> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &LimenMaterialGroupV1,
        request: limen_material_group_v1::Request,
        data: &GroupObject,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Self>,
    ) {
        if let limen_material_group_v1::Request::Destroy = request {
            dissolve_group(data);
        }
    }

    fn destroyed(
        _state: &mut Self,
        _client: ClientId,
        _resource: &LimenMaterialGroupV1,
        data: &GroupObject,
    ) {
        // A client that goes away takes its surfaces with it; a group
        // destroyed with its client needs nothing more. Dissolving it again
        // after `destroy` finds no members.
        dissolve_group(data);
    }
}

/// Its members leave the group with the next commit.
fn dissolve_group(group: &GroupObject) {
    let Some(surface) = group.parent.surface() else {
        return;
    };
    with_states(&surface, |states| {
        for r in states
            .cached_state
            .get::<SurfaceMaterials>()
            .pending()
            .regions
            .iter_mut()
            .filter(|r| r.group == Some(group.id))
        {
            r.group = None;
        }
    });
}

impl Dispatch<LimenMaterialShaderV1, ShaderObject> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &LimenMaterialShaderV1,
        _request: limen_material_shader_v1::Request,
        _data: &ShaderObject,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Self>,
    ) {
        // `destroy` is a destructor: `destroyed` follows.
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenMaterialShaderV1,
        data: &ShaderObject,
    ) {
        state.materials.shaders.remove(&data.id);
        // Destroyed: its regions are the built-in glass, outline or not.
        if state.renderer.material.dark.remove(&data.id) {
            state.mark_changed();
        }
        if state.renderer.material.program_info.contains_key(&data.id) {
            state.renderer.material.remove_program(data.id);
            // Its regions are built-in glass from the next frame.
            state.mark_changed();
        }
    }
}

impl Dispatch<LimenMaterialMaskV1, MaskObject> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &LimenMaterialMaskV1,
        _request: limen_material_mask_v1::Request,
        _data: &MaskObject,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Self>,
    ) {
        // `destroy` is a destructor: `destroyed` follows.
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenMaterialMaskV1,
        data: &MaskObject,
    ) {
        // Its regions draw nothing from the next frame.
        state.materials.masks.remove(&data.id);
        if state.renderer.material.remove_mask(data.id) {
            state.mark_changed();
        }
    }
}

/// Reads a mask's picture from `fd`: `width` × `height` bytes whose rows
/// are `stride` apart, from a regular file (a memfd is one) at its start,
/// without blocking on anything the client controls.
/// A mask's picture as `create_mask` describes it.
#[derive(Debug, Clone, Copy)]
struct MaskPicture {
    width: u32,
    height: u32,
    stride: u32,
    /// Its height's blur, in texels (0: none).
    softness: f32,
}

fn read_mask(
    fd: std::os::fd::OwnedFd,
    width: u32,
    height: u32,
    stride: u32,
) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::FileExt;
    let need = u64::from(stride) * u64::from(height - 1) + u64::from(width);
    let file = std::fs::File::from(fd);
    let meta = file
        .metadata()
        .map_err(|e| format!("its picture cannot be read: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(
            "its picture must come as a file or a memfd (a pipe or a socket could keep the compositor waiting)"
                .to_owned(),
        );
    }
    if meta.len() < need {
        return Err(format!(
            "its file holds {} bytes, fewer than the {need} of a {width} × {height} picture {stride} bytes a row",
            meta.len()
        ));
    }
    let mut bytes = vec![0; need as usize];
    file.read_exact_at(&mut bytes, 0)
        .map_err(|e| format!("its picture cannot be read: {e}"))?;
    Ok(bytes)
}

/// Reads `size` bytes of a shader's source from `fd`: a regular file (a
/// memfd is one), read at its start without blocking on anything the
/// client controls; UTF-8.
pub(crate) fn read_source(fd: std::os::fd::OwnedFd, size: u32) -> Result<String, String> {
    use std::os::unix::fs::FileExt;
    let size = size as usize;
    let max = crate::render::effects::material::MAX_SOURCE;
    if size > max {
        return Err(format!("the shader is {size} bytes; at most {max}"));
    }
    let file = std::fs::File::from(fd);
    let meta = file
        .metadata()
        .map_err(|e| format!("its source cannot be read: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(
            "its source must come as a file or a memfd (a pipe or a socket could keep the compositor waiting)"
                .to_owned(),
        );
    }
    if meta.len() < size as u64 {
        return Err(format!(
            "its source holds {} bytes, fewer than the {size} given",
            meta.len()
        ));
    }
    let mut bytes = vec![0; size];
    file.read_exact_at(&mut bytes, 0)
        .map_err(|e| format!("its source cannot be read: {e}"))?;
    String::from_utf8(bytes).map_err(|_| "its source is not UTF-8".to_owned())
}

fn source_hash(source: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut h);
    h.finish()
}

impl Limen {
    /// `create_shader`: checks and compiles the client's source and answers
    /// `ready` or `failed` before returning.
    #[allow(clippy::too_many_arguments)]
    fn create_material_shader(
        &mut self,
        client: &Client,
        resource: LimenMaterialShaderV1,
        id: u64,
        name: String,
        source: std::os::fd::OwnedFd,
        size: u32,
        flags: u32,
    ) {
        use limen_material_manager_v1::ShaderFlags;
        let name: String = name.chars().filter(|c| !c.is_control()).take(80).collect();
        let shown = if name.is_empty() {
            "a material shader"
        } else {
            &name
        };
        let mut hash = None;
        // Whether the source declares its own outline, as far as it can be
        // read (a region of version 6 then draws nothing while it is not
        // used).
        let mut outline = false;
        let checked = (|| {
            if !self.materials.shaders_allowed {
                return Err(SHADERS_OFF.to_owned());
            }
            if !crate::protocol::security::may_see(client, "limen_material_shader_v1") {
                return Err(
                    "a sandboxed client may not run shaders in the compositor; its regions are drawn with the built-in glass"
                        .to_owned(),
                );
            }
            let owned = self
                .materials
                .shaders
                .values()
                .filter(|s| s.client == client.id())
                .count();
            if owned >= MAX_SHADERS_PER_CLIENT {
                return Err(format!(
                    "a client may have {MAX_SHADERS_PER_CLIENT} material shaders at most"
                ));
            }
            let text = read_source(source, size)?;
            outline = text.contains("fn material_outline");
            let h = source_hash(&text);
            hash = Some(h);
            if let Some(why) = self.materials.tripped.get(&h) {
                return Err(why.clone());
            }
            let (module, cost) = crate::render::effects::material::wrap(&text)?;
            outline = cost.outline;
            // Version 6: a time in steps, frames at most as often.
            let fps = if flags & ShaderFlags::Paced.bits() != 0 {
                if flags & ShaderFlags::Animated.bits() == 0 {
                    return Err(
                        "it is paced but not animated: `paced` paces the time of an animated shader"
                            .to_owned(),
                    );
                }
                Some(crate::render::effects::material::pace(&cost)?)
            } else {
                None
            };
            Ok((module, fps))
        })();
        let fps = checked.as_ref().ok().and_then(|(_, f)| *f);
        let checked = checked.map(|(module, _)| module);
        let info = crate::render::passes::material::ProgramInfo {
            outline,
            animated: flags & ShaderFlags::Animated.bits() != 0,
            pointer: flags & ShaderFlags::Pointer.bits() != 0,
            fps,
            created: self.backend.now(),
        };
        let result = checked.and_then(|module| {
            self.renderer
                .material
                .set_program(&self.renderer.gpu, id, std::sync::Arc::from(module), info)
                .map_err(|e| format!("the GPU refused it: {e}"))
        });
        match result {
            Ok(()) => {
                resource.ready();
                tracing::info!(shader = shown, "material shader in use");
                self.materials.shaders.insert(
                    id,
                    ShaderRecord {
                        client: client.id(),
                        resource,
                        name,
                        hash: hash.unwrap_or_default(),
                        ready: true,
                        outline,
                    },
                );
            }
            Err(message) => {
                let message = if message.starts_with(|c: char| c.is_ascii_digit()) {
                    format!("{shown}:{message}")
                } else {
                    format!("{shown}: {message}")
                };
                resource.failed(message.clone());
                self.report_shader_error(hash, &message, false);
                if outline {
                    self.renderer.material.dark.insert(id);
                }
                self.materials.shaders.insert(
                    id,
                    ShaderRecord {
                        client: client.id(),
                        resource,
                        name,
                        hash: hash.unwrap_or_default(),
                        ready: false,
                        outline,
                    },
                );
            }
        }
    }

    /// `create_mask`: checks the picture against the limits, reads it,
    /// works out its field and makes its texture, and answers `ready` or
    /// `failed` before returning.
    fn create_mask(
        &mut self,
        client: &Client,
        resource: LimenMaterialMaskV1,
        id: u64,
        source: std::os::fd::OwnedFd,
        picture: MaskPicture,
    ) {
        use crate::render::mask::{MAX_SIDE, MAX_TEXELS};
        let MaskPicture {
            width,
            height,
            stride,
            softness,
        } = picture;
        let texels = u64::from(width) * u64::from(height);
        let made = (|| {
            if width == 0 || height == 0 {
                return Err(format!("a picture of {width} × {height} texels has none"));
            }
            if stride < width {
                return Err(format!(
                    "its rows are {stride} bytes apart, fewer than its {width} texels"
                ));
            }
            if width > MAX_SIDE || height > MAX_SIDE || texels > MAX_TEXELS {
                return Err(format!(
                    "a picture of {width} × {height} texels is too large: at most {MAX_SIDE} a side and {MAX_TEXELS} in all"
                ));
            }
            let (count, held) = self
                .materials
                .masks
                .values()
                .filter(|m| m.client == client.id() && m.ready)
                .fold((0, 0), |(n, t), m| (n + 1, t + m.texels));
            if count >= MAX_MASKS_PER_CLIENT {
                return Err(format!(
                    "a client may have {MAX_MASKS_PER_CLIENT} masks at most"
                ));
            }
            if held + texels > MAX_MASK_TEXELS_PER_CLIENT {
                return Err(format!(
                    "a client's masks may hold {MAX_MASK_TEXELS_PER_CLIENT} texels at most, and its others hold {held}"
                ));
            }
            if !self
                .materials
                .take_mask_allowance(client.id(), std::time::Instant::now())
            {
                return Err(format!(
                    "masks are made {MASK_BURST} at once and then {MASK_RATE} a second at most"
                ));
            }
            let bytes = read_mask(source, width, height, stride)?;
            let field = crate::render::mask::field_of(&bytes, width, height, stride, softness)
                .ok_or_else(|| "its picture does not fit its file".to_owned())?;
            self.renderer
                .material
                .set_mask(&self.renderer.gpu, id, std::sync::Arc::new(field))
                .map_err(|e| format!("the GPU refused it: {e}"))
        })();
        let ready = match made {
            Ok(()) => {
                resource.ready();
                true
            }
            Err(message) => {
                tracing::debug!("a mask is refused: {message}");
                resource.failed(message);
                false
            }
        };
        self.materials.masks.insert(
            id,
            MaskRecord {
                client: client.id(),
                resource,
                texels: if ready { texels } else { 0 },
                ready,
            },
        );
    }

    /// A new device: the masks' textures are made again on it from their
    /// fields; a mask the new device refuses is answered `failed` (its
    /// regions draw nothing).
    pub(crate) fn masks_device_replaced(
        &mut self,
        masks: Vec<(u64, std::sync::Arc<crate::render::mask::Field>)>,
    ) {
        for (id, field) in masks {
            if let Err(e) = self
                .renderer
                .material
                .set_mask(&self.renderer.gpu, id, field)
                && let Some(record) = self.materials.masks.get_mut(&id)
                && record.ready
            {
                record.ready = false;
                record.texels = 0;
                record
                    .resource
                    .failed(format!("the new GPU refused it: {e}"));
            }
        }
    }

    /// Allows or forbids clients' material shaders (`limen.toml` `[render]
    /// material_shaders`, live). Forbidden: every shader in use is
    /// answered `failed` and its regions are the built-in glass from the
    /// next frame, `create_shader` is answered `failed`, and clients that
    /// connect from then on see the manager at version 4, without shaders.
    /// Allowed again: clients that connect from then on see version 5;
    /// those that connected while they were allowed may make shaders
    /// again.
    pub fn set_material_shaders(&mut self, allowed: bool) {
        if self.materials.shaders_allowed == allowed {
            return;
        }
        self.materials.shaders_allowed = allowed;
        tracing::info!(allowed, "clients' material shaders");
        if allowed {
            return;
        }
        let ids: Vec<u64> = self.materials.shaders.keys().copied().collect();
        for id in ids {
            self.renderer.material.remove_program(id);
            let Some(record) = self.materials.shaders.get_mut(&id) else {
                continue;
            };
            if record.ready {
                record.ready = false;
                record
                    .resource
                    .failed(format!("{}: {SHADERS_OFF}", record.name));
                if record.outline {
                    self.renderer.material.dark.insert(id);
                }
            }
        }
        self.mark_changed();
    }

    /// Whether clients' material shaders are allowed (tests).
    pub fn material_shaders_allowed(&self) -> bool {
        self.materials.shaders_allowed
    }

    /// Says a shader's error once per source: in the log at error level
    /// (warning for `slow`: the watchdog's time budget, which a software
    /// renderer under load meets with any shader) and
    /// in the status file (`<socket>.shaders`, `material error …`).
    fn report_shader_error(&mut self, hash: Option<u64>, message: &str, slow: bool) {
        if let Some(h) = hash
            && !self.materials.reported.insert(h)
        {
            return;
        }
        self.materials.shader_errors += 1;
        if slow {
            tracing::warn!(
                "material shader: {message}; its regions are drawn with the built-in glass"
            );
        } else {
            tracing::error!(
                "material shader: {message}; its regions are drawn with the built-in glass"
            );
        }
        self.effect_shaders
            .set_material_error(Some(message.to_owned()));
    }

    /// Switches client shader `id` off: its regions are built-in glass from
    /// the next frame, its client hears `failed`, its source stays off for
    /// the session, and the error is reported once.
    pub(crate) fn switch_off_material_shader(&mut self, id: u64, why: &str) {
        self.switch_off_material_shader_as(id, why, false);
    }

    /// [`Self::switch_off_material_shader`], `slow`: by the watchdog's time
    /// budget (logged as a warning).
    fn switch_off_material_shader_as(&mut self, id: u64, why: &str, slow: bool) {
        self.renderer.material.remove_program(id);
        let Some(record) = self.materials.shaders.get_mut(&id) else {
            return;
        };
        if !record.ready {
            return;
        }
        record.ready = false;
        if record.outline {
            self.renderer.material.dark.insert(id);
        }
        let message = format!("{}: {why}", record.name);
        record.resource.failed(message.clone());
        let hash = record.hash;
        // Without the name: a shader made again from it is named as it is.
        self.materials.tripped.insert(hash, why.to_owned());
        self.materials.shaders_switched_off += 1;
        self.report_shader_error(Some(hash), &message, slow);
        self.mark_changed();
    }

    /// After an output's frame: what it showed of client shaders, and the
    /// watchdog's verdicts on what the GPU measured so far. `rendered`: the
    /// frame was drawn (not unchanged, failed or on a lost device); only such
    /// a frame says what is shown. Whether an animated shader is shown on
    /// that output now.
    pub(crate) fn material_frame_done(
        &mut self,
        output: &str,
        shown: crate::render::passes::material::CustomShown,
        rendered: bool,
    ) -> bool {
        let outputs: Vec<String> = self.scene.outputs().iter().map(|o| o.name()).collect();
        self.materials
            .shown
            .retain(|name, _| outputs.contains(name));
        // A frame that changed nothing (or was not drawn) shows what the
        // last one showed.
        if rendered {
            let programs = &self.renderer.material.program_info;
            let paced = shown
                .drawn
                .iter()
                .filter(|id| {
                    programs
                        .get(id)
                        .is_some_and(|p| p.animated && p.fps.is_some())
                })
                .copied()
                .collect();
            self.materials.shown.insert(
                output.to_owned(),
                ShaderShown {
                    animated: shown.animated,
                    pointer: shown.pointer,
                    paced,
                },
            );
            self.materials.last_drawn = shown.drawn;
        }
        let animated = self.materials.shown.get(output).is_some_and(|s| s.animated);
        let budget = self.renderer.material.watch.budget;
        let window_bit = crate::render::passes::material::WINDOW_SHADER_IDS;
        let (windows, materials): (Vec<u64>, Vec<u64>) = self
            .renderer
            .material
            .watch
            .collect()
            .into_iter()
            .partition(|id| id & window_bit != 0);
        let hook_bit = crate::render::passes::material::HOOK_SHADER_IDS;
        let (hooks, materials): (Vec<u64>, Vec<u64>) =
            materials.into_iter().partition(|id| id & hook_bit != 0);
        let windows: Vec<u64> = windows.into_iter().map(|id| id & !window_bit).collect();
        for id in hooks {
            let index = (id & !hook_bit) as usize;
            if let Some(kind) = crate::render::effects::EffectKind::HOOKS
                .get(index)
                .copied()
            {
                let message = format!(
                    "frames drawing it took more than {:.1} ms of the GPU, {} times in its last {} frames; limen's own is used for the rest of the session",
                    budget.as_secs_f64() * 1000.0,
                    crate::render::passes::material::WATCH_STRIKES,
                    crate::render::passes::material::WATCH_WINDOW,
                );
                self.effect_over_budget(kind, &message);
            }
        }
        let animated_window = self.window_shaders_frame_done(output, rendered, &windows);
        for id in materials {
            self.switch_off_material_shader_as(
                id,
                &format!(
                    "frames drawing it took more than {:.1} ms of the GPU, {} times in its last {} frames; switched off until its source changes",
                    budget.as_secs_f64() * 1000.0,
                    crate::render::passes::material::WATCH_STRIKES,
                    crate::render::passes::material::WATCH_WINDOW,
                ),
                true,
            );
        }
        animated || animated_window
    }

    /// A new device: the client shaders' pipelines are made again on it
    /// from their checked modules. A shader drawn in the last frame before
    /// a loss is a suspect: the first time it is made again (a device is
    /// lost for other reasons too: a reset, a suspend), the second time it
    /// is taken for the cause and switched off; so is one the new device
    /// refuses.
    pub(crate) fn material_shaders_device_replaced(
        &mut self,
        programs: Vec<(
            u64,
            std::sync::Arc<str>,
            crate::render::passes::material::ProgramInfo,
        )>,
        suspects: Vec<u64>,
    ) {
        for (id, module, info) in programs {
            if suspects.contains(&id)
                && let Some(hash) = self.materials.shaders.get(&id).map(|r| r.hash)
            {
                let strikes = self.materials.loss_strikes.entry(hash).or_default();
                *strikes += 1;
                if *strikes >= 2 {
                    self.switch_off_material_shader(
                        id,
                        "the GPU was lost twice while it was drawn; switched off until its source changes",
                    );
                    continue;
                }
            }
            if let Err(e) = self
                .renderer
                .material
                .set_program(&self.renderer.gpu, id, module, info)
            {
                self.switch_off_material_shader(id, &format!("the new GPU refused it: {e}"));
            }
        }
    }
}

impl GlobalDispatch<ExtBackgroundEffectManagerV1, ()> for Limen {
    fn bind(
        state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ExtBackgroundEffectManagerV1>,
        _data: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let manager = init.init(resource, ());
        manager.capabilities(state.materials.effect_capabilities());
        state.materials.effect_managers.push(manager);
    }
}

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        manager: &ExtBackgroundEffectManagerV1,
        request: ext_background_effect_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_background_effect_manager_v1::Request::GetBackgroundEffect { id, surface } => {
                let object = Arc::new(EffectObject {
                    surface: surface.downgrade(),
                    alive: AtomicBool::new(true),
                });
                let taken = with_states(&surface, |states| {
                    states
                        .data_map
                        .insert_if_missing_threadsafe(BackgroundEffectOwner::default);
                    let mut owner = states
                        .data_map
                        .get::<BackgroundEffectOwner>()
                        .unwrap()
                        .0
                        .lock()
                        .unwrap();
                    if owner.is_some() {
                        return true;
                    }
                    *owner = Some(object.clone());
                    drop(states.cached_state.get::<SurfaceBackgroundEffect>());
                    false
                });
                if taken {
                    object.alive.store(false, Ordering::Release);
                    init.init(id, object);
                    manager.post_error(
                        ext_background_effect_manager_v1::Error::BackgroundEffectExists,
                        "the surface already has a background effect object",
                    );
                    return;
                }
                init.init(id, object);
            }
            ext_background_effect_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        resource: &ExtBackgroundEffectManagerV1,
        _data: &(),
    ) {
        state.materials.effect_managers.retain(|m| m != resource);
    }
}

impl Dispatch<ExtBackgroundEffectSurfaceV1, Arc<EffectObject>> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &ExtBackgroundEffectSurfaceV1,
        request: ext_background_effect_surface_v1::Request,
        data: &Arc<EffectObject>,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_background_effect_surface_v1::Request::SetBlurRegion { region } => {
                let Ok(surface) = data.surface.upgrade() else {
                    resource.post_error(
                        ext_background_effect_surface_v1::Error::SurfaceDestroyed,
                        "the surface has been destroyed",
                    );
                    return;
                };
                if !data.alive.load(Ordering::Acquire) {
                    return;
                }
                let rects = region.as_ref().map(region_rects).unwrap_or_default();
                with_states(&surface, |states| {
                    states
                        .cached_state
                        .get::<SurfaceBackgroundEffect>()
                        .pending()
                        .blur = rects;
                });
            }
            ext_background_effect_surface_v1::Request::Destroy => release_effect_object(data),
            _ => {}
        }
    }

    fn destroyed(
        _state: &mut Self,
        _client: ClientId,
        _resource: &ExtBackgroundEffectSurfaceV1,
        data: &Arc<EffectObject>,
    ) {
        release_effect_object(data);
    }
}

/// The most rectangles a wl_region may have before the rest is ignored.
const MAX_REGION_RECTS: usize = 64;

fn region_rects(region: &WlRegion) -> Vec<Rectangle<i32, Logical>> {
    decompose_region(&get_region_attributes(region))
}

/// Turns a wl_region (rectangles added and subtracted in order) into
/// non-overlapping rectangles: the plane is cut into cells along every
/// rectangle edge, each cell is tested, and runs of cells are merged row by
/// row.
pub fn decompose_region(region: &RegionAttributes) -> Vec<Rectangle<i32, Logical>> {
    let rects = &region.rects[..region.rects.len().min(MAX_REGION_RECTS)];
    let mut xs: Vec<i32> = Vec::new();
    let mut ys: Vec<i32> = Vec::new();
    for (_, r) in rects {
        if r.size.w <= 0 || r.size.h <= 0 {
            continue;
        }
        xs.extend([r.loc.x, r.loc.x + r.size.w]);
        ys.extend([r.loc.y, r.loc.y + r.size.h]);
    }
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();

    let inside = |x: i32, y: i32| {
        let mut inside = false;
        for (kind, r) in rects {
            let hit =
                x >= r.loc.x && x < r.loc.x + r.size.w && y >= r.loc.y && y < r.loc.y + r.size.h;
            if hit {
                inside = matches!(kind, RectangleKind::Add);
            }
        }
        inside
    };

    let mut out: Vec<Rectangle<i32, Logical>> = Vec::new();
    // Runs of the previous row, to merge rows with identical runs.
    let mut previous: Vec<usize> = Vec::new();
    for row in ys.windows(2) {
        let (y0, y1) = (row[0], row[1]);
        let mut runs: Vec<(i32, i32)> = Vec::new();
        for col in xs.windows(2) {
            let (x0, x1) = (col[0], col[1]);
            if !inside(x0, y0) {
                continue;
            }
            match runs.last_mut() {
                Some(run) if run.1 == x0 => run.1 = x1,
                _ => runs.push((x0, x1)),
            }
        }
        let mut current = Vec::with_capacity(runs.len());
        for (x0, x1) in runs {
            let merged = previous.iter().copied().find(|&i| {
                let r: &Rectangle<i32, Logical> = &out[i];
                r.loc.x == x0 && r.size.w == x1 - x0 && r.loc.y + r.size.h == y0
            });
            match merged {
                Some(i) => {
                    out[i].size.h += y1 - y0;
                    current.push(i);
                }
                None => {
                    out.push(Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into()));
                    current.push(out.len() - 1);
                }
            }
        }
        previous = current;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_animated_shader_is_drawn_in_step_with_a_fast_monitor() {
        let ms = |mhz| shader_step(mhz).map(|d| (d.as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
        // 240 Hz: every fourth refresh (60 a second), asked half a refresh early.
        assert_eq!(ms(240_000), Some(14.6));
        // 144 Hz: every other one (72).
        assert_eq!(ms(144_000), Some(10.4));
        assert_eq!(ms(100_000), Some(15.0));
        for mhz in [0, 59_950, 60_000, 75_000] {
            assert_eq!(shader_step(mhz), None, "{mhz}");
        }
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn area(rects: &[Rectangle<i32, Logical>]) -> i32 {
        rects.iter().map(|r| r.size.w * r.size.h).sum()
    }

    #[test]
    fn one_rectangle_stays_one() {
        let region = RegionAttributes {
            rects: vec![(RectangleKind::Add, rect(10, 20, 30, 40))],
        };
        assert_eq!(decompose_region(&region), vec![rect(10, 20, 30, 40)]);
    }

    #[test]
    fn overlapping_rectangles_do_not_overlap_afterwards() {
        let region = RegionAttributes {
            rects: vec![
                (RectangleKind::Add, rect(0, 0, 100, 100)),
                (RectangleKind::Add, rect(50, 50, 100, 100)),
            ],
        };
        let rects = decompose_region(&region);
        assert_eq!(area(&rects), 100 * 100 * 2 - 50 * 50);
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                assert!(!a.overlaps(*b), "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn subtraction_cuts_a_hole() {
        let region = RegionAttributes {
            rects: vec![
                (RectangleKind::Add, rect(0, 0, 90, 90)),
                (RectangleKind::Subtract, rect(30, 30, 30, 30)),
            ],
        };
        let rects = decompose_region(&region);
        assert_eq!(area(&rects), 90 * 90 - 30 * 30);
        assert!(rects.iter().all(|r| !r.overlaps(rect(30, 30, 30, 30))));
        assert_eq!(rects.len(), 4);
    }

    #[test]
    fn empty_region_is_empty() {
        assert!(decompose_region(&RegionAttributes::default()).is_empty());
    }
}
