//! Surface basics beyond wl_compositor: `wp_viewporter`,
//! `wp_fractional_scale_v1`, `wp_single_pixel_buffer_v1`,
//! `wp_alpha_modifier_v1`, `wp_content_type_v1` and `wp_tearing_control_v1`,
//! and what surfaces are told about the output they are on.
//!
//! - The viewport (crop and scale) is applied by smithay's surface view
//!   (`RendererSurfaceState::view`), which the scene and the renderer read:
//!   the source rectangle picks the texture coordinates, the destination size
//!   is the surface's size.
//! - Output scale is a real fractional value. Surfaces get the scale as
//!   `wp_fractional_scale_v1.preferred_scale` (in 120ths) and, for
//!   `wl_surface` version 6, the integer `preferred_buffer_scale` (the scale
//!   rounded up) and `preferred_buffer_transform`; every surface of the scene
//!   gets `wl_surface.enter` for the output. These go out when a surface is
//!   created, when a fractional-scale object is made, and after every frame
//!   (only changes are sent).
//! - Single-pixel buffers are imported as 1x1 textures (`render::import`).
//! - The alpha modifier multiplies the surface's opacity in the compose pass
//!   (the surface alone, not its subsurfaces).
//! - Content type and tearing hints are double-buffered surface state, kept
//!   in smithay's cached state; [`presentation_hints`] reads what a surface
//!   committed last, for the backend (a fullscreen game asking for async
//!   flips, a video asking for a matching refresh rate).

use smithay::{
    delegate_alpha_modifier, delegate_content_type, delegate_fractional_scale,
    delegate_single_pixel_buffer, delegate_viewporter,
    output::Output,
    reexports::{
        wayland_protocols::wp::{
            content_type::v1::server::wp_content_type_v1,
            tearing_control::v1::server::{
                wp_tearing_control_manager_v1::{self, WpTearingControlManagerV1},
                wp_tearing_control_v1::{self, WpTearingControlV1},
            },
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::GlobalId, protocol::wl_surface::WlSurface,
        },
    },
    utils::Transform,
    wayland::{
        alpha_modifier::{AlphaModifierState, AlphaModifierSurfaceCachedState},
        compositor::{
            Cacheable, SurfaceData, TraversalAction, send_surface_state, with_states,
            with_surface_tree_downward,
        },
        content_type::{ContentTypeState, ContentTypeSurfaceCachedState},
        fractional_scale::{
            FractionalScaleHandler, FractionalScaleManagerState, with_fractional_scale,
        },
        single_pixel_buffer::SinglePixelBufferState,
        viewporter::ViewporterState,
    },
};

use crate::Limen;

/// The globals of this module.
#[derive(Debug)]
pub struct SurfaceGlobals {
    pub viewporter: ViewporterState,
    pub fractional_scale: FractionalScaleManagerState,
    pub single_pixel_buffer: SinglePixelBufferState,
    pub alpha_modifier: AlphaModifierState,
    pub content_type: ContentTypeState,
    pub tearing_control: GlobalId,
}

impl SurfaceGlobals {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            viewporter: ViewporterState::new::<Limen>(dh),
            fractional_scale: FractionalScaleManagerState::new::<Limen>(dh),
            single_pixel_buffer: SinglePixelBufferState::new::<Limen>(dh),
            alpha_modifier: AlphaModifierState::new::<Limen>(dh),
            content_type: ContentTypeState::new::<Limen>(dh),
            tearing_control: dh.create_global::<Limen, WpTearingControlManagerV1, ()>(1, ()),
        }
    }
}

/// The scale a surface on `output` should draw at, and the integer scale for
/// clients that only know `wl_surface.preferred_buffer_scale`.
pub fn output_scales(output: &Output) -> (f64, i32) {
    let scale = output.current_scale().fractional_scale();
    (scale, scale.ceil().max(1.0) as i32)
}

/// Tells one surface the scale and transform of `output` (only what changed
/// since it was last told).
pub fn send_output_state(surface: &WlSurface, states: &SurfaceData, output: &Output) {
    let (fractional, integer) = output_scales(output);
    send_surface_state(surface, states, integer, output.current_transform());
    with_fractional_scale(states, |fs| fs.set_preferred_scale(fractional));
}

/// `wl_surface.enter` and the preferred scales for every surface of a tree
/// (subsurfaces included). The output remembers which surfaces it entered,
/// so calling this every frame sends each event once.
pub fn enter_output_tree(root: &WlSurface, output: &Output) {
    with_surface_tree_downward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |surface, states, _| {
            output.enter(surface);
            send_output_state(surface, states, output);
        },
        |_, _, _| true,
    );
}

/// `wl_subsurface.set_position` takes effect when the parent's state is
/// applied, for synchronized and desynchronized subsurfaces alike. smithay
/// keeps the position in the child's cached state, so for a desynchronized
/// child it would wait for the child's own next commit; this post-commit
/// hook on every surface moves its desynchronized children's pending
/// positions in when the parent's state applies.
pub fn add_subsurface_position_hook(surface: &WlSurface) {
    use smithay::wayland::compositor::{
        SubsurfaceCachedState, add_post_commit_hook, get_children, is_sync_subsurface,
    };
    add_post_commit_hook::<Limen, _>(surface, |_, _, surface| {
        for child in get_children(surface) {
            if is_sync_subsurface(&child) {
                continue;
            }
            with_states(&child, |states| {
                let mut cached = states.cached_state.get::<SubsurfaceCachedState>();
                let location = cached.pending().location;
                cached.current().location = location;
            });
        }
    });
}

/// The alpha a surface asked for with `wp_alpha_modifier_surface_v1`; one
/// without a modifier is opaque as it is.
pub fn alpha_multiplier(states: &SurfaceData) -> f32 {
    states
        .cached_state
        .get::<AlphaModifierSurfaceCachedState>()
        .current()
        .multiplier_f32()
        .unwrap_or(1.0)
}

/// What a surface has said about its content, for the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationHints {
    pub content_type: wp_content_type_v1::Type,
    /// `wp_tearing_control_v1`: the client prefers async page flips (tearing)
    /// over waiting for the vertical blank.
    pub allow_tearing: bool,
}

/// The content type and tearing hint `surface` committed last.
pub fn presentation_hints(surface: &WlSurface) -> PresentationHints {
    with_states(surface, |states| PresentationHints {
        content_type: *states
            .cached_state
            .get::<ContentTypeSurfaceCachedState>()
            .current()
            .content_type(),
        allow_tearing: states
            .cached_state
            .get::<TearingCachedState>()
            .current()
            .allow_tearing,
    })
}

/// The name a content type has in the debug state.
pub fn content_type_name(content_type: wp_content_type_v1::Type) -> &'static str {
    match content_type {
        wp_content_type_v1::Type::Photo => "photo",
        wp_content_type_v1::Type::Video => "video",
        wp_content_type_v1::Type::Game => "game",
        _ => "none",
    }
}

impl FractionalScaleHandler for Limen {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let output = self.backend.output().clone();
        with_states(&surface, |states| {
            send_output_state(&surface, states, &output)
        });
    }
}

delegate_viewporter!(Limen);
delegate_fractional_scale!(Limen);
delegate_single_pixel_buffer!(Limen);
delegate_alpha_modifier!(Limen);
delegate_content_type!(Limen);

// wp_tearing_control_v1: smithay 0.7 has no implementation; this one keeps
// the hint as double-buffered surface state.

/// The tearing hint of a surface, double-buffered.
#[derive(Debug, Default, Clone, Copy)]
pub struct TearingCachedState {
    pub allow_tearing: bool,
}

impl Cacheable for TearingCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// Marks a surface that has a tearing-control object.
#[derive(Debug, Default)]
struct HasTearingControl(std::sync::atomic::AtomicBool);

impl GlobalDispatch<WpTearingControlManagerV1, ()> for Limen {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WpTearingControlManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WpTearingControlManagerV1, ()> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WpTearingControlManagerV1,
        request: wp_tearing_control_manager_v1::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use std::sync::atomic::Ordering;
        match request {
            wp_tearing_control_manager_v1::Request::GetTearingControl { id, surface } => {
                let exists = with_states(&surface, |states| {
                    states
                        .data_map
                        .insert_if_missing_threadsafe(HasTearingControl::default);
                    states
                        .data_map
                        .get::<HasTearingControl>()
                        .unwrap()
                        .0
                        .swap(true, Ordering::AcqRel)
                });
                if exists {
                    surface.post_error(
                        wp_tearing_control_manager_v1::Error::TearingControlExists,
                        "the surface already has a tearing control object",
                    );
                    return;
                }
                data_init.init(id, surface.downgrade());
            }
            wp_tearing_control_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<WpTearingControlV1, Weak<WlSurface>> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WpTearingControlV1,
        request: wp_tearing_control_v1::Request,
        data: &Weak<WlSurface>,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let Ok(surface) = data.upgrade() else {
            return;
        };
        let allow = match request {
            wp_tearing_control_v1::Request::SetPresentationHint { hint } => {
                hint == smithay::reexports::wayland_server::WEnum::Value(
                    wp_tearing_control_v1::PresentationHint::Async,
                )
            }
            // Destroying the object goes back to vsync with the next commit.
            wp_tearing_control_v1::Request::Destroy => false,
            _ => return,
        };
        with_states(&surface, |states| {
            states
                .cached_state
                .get::<TearingCachedState>()
                .pending()
                .allow_tearing = allow;
        });
    }

    fn destroyed(
        _state: &mut Self,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &WpTearingControlV1,
        data: &Weak<WlSurface>,
    ) {
        if let Ok(surface) = data.upgrade() {
            with_states(&surface, |states| {
                if let Some(flag) = states.data_map.get::<HasTearingControl>() {
                    flag.0.store(false, std::sync::atomic::Ordering::Release);
                }
            });
        }
    }
}

/// The buffer transform that maps a point in surface coordinates (normalized
/// to 0..1) to the buffer's normalized texture coordinates.
pub fn surface_to_buffer_uv(transform: Transform, point: [f64; 2]) -> [f64; 2] {
    let p = transform.transform_point_in(
        smithay::utils::Point::<f64, smithay::utils::Logical>::from((point[0], point[1])),
        &smithay::utils::Size::from((1.0, 1.0)),
    );
    [p.x, p.y]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_transforms_map_the_corners() {
        // As smithay maps surface to buffer coordinates (`to_buffer`): with
        // transform 90 the surface's top-left shows the buffer's top-right.
        assert_eq!(
            surface_to_buffer_uv(Transform::Normal, [0.0, 0.0]),
            [0.0, 0.0]
        );
        assert_eq!(surface_to_buffer_uv(Transform::_90, [0.0, 0.0]), [1.0, 0.0]);
        assert_eq!(
            surface_to_buffer_uv(Transform::_180, [0.0, 0.0]),
            [1.0, 1.0]
        );
        assert_eq!(
            surface_to_buffer_uv(Transform::Flipped, [0.0, 0.0]),
            [1.0, 0.0]
        );
        assert_eq!(
            surface_to_buffer_uv(Transform::Flipped90, [1.0, 0.0]),
            [0.0, 1.0]
        );
    }
}
