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
    limen_material_region_v1::{self, LimenMaterialRegionV1},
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
}

impl MaterialRegion {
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

static NEXT_REGION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_GROUP_ID: AtomicU64 = AtomicU64::new(1);

/// The globals and the compositor-side switches of both protocols.
#[derive(Debug)]
pub struct MaterialsState {
    _manager_global: GlobalId,
    _background_effect_global: GlobalId,
    managers: Vec<LimenMaterialManagerV1>,
    effect_managers: Vec<ExtBackgroundEffectManagerV1>,
    high_contrast: bool,
}

impl MaterialsState {
    pub fn new(dh: &DisplayHandle, high_contrast: bool) -> Self {
        Self {
            _manager_global: dh.create_global::<Limen, LimenMaterialManagerV1, ()>(
                limen_protocols::materials::VERSION,
                (),
            ),
            _background_effect_global: dh
                .create_global::<Limen, ExtBackgroundEffectManagerV1, ()>(1, ()),
            managers: Vec::new(),
            effect_managers: Vec::new(),
            high_contrast,
        }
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

impl GlobalDispatch<LimenMaterialManagerV1, ()> for Limen {
    fn bind(
        state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<LimenMaterialManagerV1>,
        _data: &(),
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
}

impl Dispatch<LimenMaterialManagerV1, ()> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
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
                init.init(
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
                            .push(MaterialRegion::new(region_id));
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
