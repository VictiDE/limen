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
//!   rounded up) and `preferred_buffer_transform`. A drawn surface gets
//!   `wl_surface.enter` for every output that shows part of it and `leave`
//!   for the others; its preferred scale is the highest scale among them
//!   (so it is sharp everywhere; an output of lower scale shrinks it) and
//!   its preferred transform that of the output showing most of it. A
//!   surface not drawn (not mapped yet, hidden) is told the scale and
//!   transform of the output it would be on: where its node's target is,
//!   its layer's output, else the primary output; it gets `enter` for that
//!   output once, before its first buffer, and keeps its outputs while
//!   hidden. These go out when a surface is created, when a
//!   fractional-scale object is made, and after every frame (only changes
//!   are sent).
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
            mark_told(states);
            send_output_state(surface, states, output);
        },
        |_, _, _| true,
    );
}

/// `wl_surface.leave` of `output` for every surface of a tree.
pub fn leave_output_tree(root: &WlSurface, output: &Output) {
    with_surface_tree_downward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |surface, _, _| output.leave(surface),
        |_, _, _| true,
    );
}

/// Every surface of a tree is on `on` (the output showing most of it
/// first) and on no other of `all`.
pub fn set_tree_outputs(root: &WlSurface, on: &[Output], all: &[Output]) {
    with_surface_tree_downward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |surface, states, _| set_surface_outputs(surface, states, on, all),
        |_, _, _| true,
    );
}

/// `enter` for each of `on`, `leave` for the rest of `all`, and the
/// preferred scale and transform from `on` (see the module
/// documentation). Nothing changes for an empty `on`, except leaving.
pub fn set_surface_outputs(
    surface: &WlSurface,
    states: &SurfaceData,
    on: &[Output],
    all: &[Output],
) {
    for output in all {
        if on.contains(output) {
            output.enter(surface);
        } else {
            output.leave(surface);
        }
    }
    let Some(first) = on.first() else {
        return;
    };
    mark_told(states);
    let scale = on
        .iter()
        .map(|o| o.current_scale().fractional_scale())
        .fold(f64::MIN, f64::max);
    send_surface_state(
        surface,
        states,
        scale.ceil().max(1.0) as i32,
        first.current_transform(),
    );
    with_fractional_scale(states, |fs| fs.set_preferred_scale(scale));
}

/// Set once a surface has been told about an output.
#[derive(Debug, Default)]
struct OutputsTold(std::sync::atomic::AtomicBool);

fn mark_told(states: &SurfaceData) {
    states
        .data_map
        .insert_if_missing_threadsafe(OutputsTold::default);
    if let Some(t) = states.data_map.get::<OutputsTold>() {
        t.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn was_told(states: &SurfaceData) -> bool {
    states
        .data_map
        .get::<OutputsTold>()
        .is_some_and(|t| t.0.load(std::sync::atomic::Ordering::Relaxed))
}

impl Limen {
    /// Tells every surface of the scene which outputs it is on and the
    /// scale and transform to draw at (see the module documentation).
    /// Called after every frame and when outputs change; only changes go
    /// out.
    pub(crate) fn send_output_state_to_surfaces(&mut self) {
        use smithay::reexports::wayland_server::backend::ObjectId;
        use std::collections::HashMap;
        let all = self.scene.outputs().to_vec();
        if all.is_empty() {
            return;
        }
        // Drawn surfaces: where they are drawn, with how much of each.
        let mut drawn: HashMap<ObjectId, (WlSurface, Vec<(Output, f64)>)> = HashMap::new();
        for s in self.scene.visible_surfaces() {
            let entry = drawn
                .entry(s.surface.id())
                .or_insert_with(|| (s.surface.clone(), Vec::new()));
            for output in &all {
                let a = crate::output::overlap(s.drawn(), crate::output::logical_area(output));
                if a <= 0.0 {
                    continue;
                }
                match entry.1.iter_mut().find(|(o, _)| o == output) {
                    Some((_, total)) => *total += a,
                    None => entry.1.push((output.clone(), a)),
                }
            }
        }
        for (surface, mut on) in drawn.values().cloned() {
            on.sort_by(|a, b| b.1.total_cmp(&a.1));
            let on: Vec<Output> = on.into_iter().map(|(o, _)| o).collect();
            with_states(&surface, |states| {
                set_surface_outputs(&surface, states, &on, &all)
            });
        }
        // The rest: the output each would be on.
        for (root, expected) in self.expected_outputs() {
            with_surface_tree_downward(
                &root,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |surface, states, _| {
                    if drawn.contains_key(&surface.id()) {
                        return;
                    }
                    if !was_told(states) {
                        expected.enter(surface);
                        mark_told(states);
                    }
                    send_output_state(surface, states, &expected);
                },
                |_, _, _| true,
            );
        }
    }

    /// Every root surface of the scene and the output it would be on if it
    /// were drawn now.
    fn expected_outputs(&self) -> Vec<(WlSurface, Output)> {
        use smithay::desktop::PopupManager;
        let Some(primary) = self.scene.primary_output().cloned() else {
            return Vec::new();
        };
        let at_target = |props: &crate::scene::NodeProps, content| -> Output {
            if !props.position.is_initialized() {
                return primary.clone();
            }
            let [x, y] = props.position.target();
            let [w, h] = props.box_target(content);
            let scale = props.scale.target()[0];
            self.scene
                .output_for_rect([x, y, w * scale, h * scale])
                .cloned()
                .unwrap_or_else(|| primary.clone())
        };
        let mut out = Vec::new();
        for node in self.scene.toplevels() {
            let output = match node.placement {
                crate::scene::Placement::None => primary.clone(),
                _ => at_target(&node.props, node.committed_size()),
            };
            out.push((node.wl_surface().clone(), output.clone()));
            for (popup, _) in PopupManager::popups_for_surface(node.wl_surface()) {
                out.push((popup.wl_surface().clone(), output.clone()));
            }
            for d in &node.decorations {
                out.push((d.surface.clone(), output.clone()));
            }
        }
        for shell in self.scene.shells() {
            let content = crate::scene::tree::surface_size(&shell.surface);
            out.push((shell.surface.clone(), at_target(&shell.props, content)));
        }
        for layer in self.scene.layers() {
            out.push((layer.surface.wl_surface().clone(), layer.output.clone()));
            for (popup, _) in PopupManager::popups_for_surface(layer.surface.wl_surface()) {
                out.push((popup.wl_surface().clone(), layer.output.clone()));
            }
        }
        for entry in self.scene.lock.entries() {
            if entry.surface.alive() {
                out.push((entry.surface.wl_surface().clone(), entry.output.clone()));
            }
        }
        out
    }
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
    /// The scale of the primary output for now; the surface is told its own
    /// output's after the next frame.
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let Some(output) = self.scene.primary_output().cloned() else {
            return;
        };
        with_states(&surface, |states| {
            send_output_state(&surface, states, &output)
        });
        self.send_output_state_to_surfaces();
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
        resource: &WpTearingControlManagerV1,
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
                    // The manager's error (on the wl_surface, its code read
                    // as wl_surface.invalid_scale).
                    resource.post_error(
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
