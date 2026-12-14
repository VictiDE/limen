//! Wayland protocol handlers, on smithay's protocol implementations and the
//! generated `limen-protocols` bindings.
//!
//! - `compositor`: wl_compositor, wl_subcompositor, wl_shm, wl_buffer
//! - [`frame_callbacks`]: frame callbacks of surfaces not drawn or gone
//! - [`fixes`]: `wl_fixes`, registries a client can destroy
//! - [`dmabuf`]: zwp_linux_dmabuf_v1, wp_linux_drm_syncobj_manager_v1
//! - `xdg`: xdg_wm_base (toplevels, popups), xdg-decoration
//! - `output`: wl_output with xdg-output, wp_presentation
//! - [`output_management`]: `wlr-output-management-unstable-v1`, for
//!   `wlr-randr`, `kanshi`, `wdisplays`
//! - [`gamma`]: `wlr-gamma-control-unstable-v1`, for night light
//!   (`wlsunset`, `gammastep`)
//! - [`output_power`]: `wlr-output-power-management-unstable-v1`, monitors
//!   powered off and on (the lock daemon's idle timeout, `wlopm`)
//! - `layer`: wlr-layer-shell
//! - [`wm`]: `limen_window_management_v1`, the window manager
//! - [`materials`]: `limen_materials_v1` and `ext-background-effect-v1`
//! - [`lock`]: `ext-session-lock-v1`, the screen lock
//! - [`idle`]: `ext-idle-notify-v1` and `zwp_idle_inhibit_manager_v1`
//! - [`activation`]: `xdg-activation-v1`, reported to the window manager
//! - [`toplevel_management`] serves the windows to taskbars
//!   (`wlr-foreign-toplevel-management-unstable-v1`)
//! - [`workspaces`] serves the window manager's workspaces to bars
//!   (`ext-workspace-v1`)
//! - [`pointer_position`] tells trusted clients where the pointer is
//!   (`limen_pointer_position_v1`)
//!
//! - [`clients`]: the client protocols beyond the core, held together:
//!   [`surface`] (viewporter, fractional scale, single-pixel buffers, alpha
//!   modifier, content type, tearing control), [`cursor`] (cursor shapes)
//! - `popup`: popup placement, grabs, popups of layer surfaces
//! - [`selection`]: clipboard, drag and drop, primary selection, data control
//! - [`pointer_ext`]: pointer constraints, relative pointer, gestures, touch
//! - [`keyboard_ext`]: text input, input method, virtual keyboard, shortcut
//!   inhibitors
//! - [`security`]: security contexts and the predicate for privileged globals
//! - [`launcher`]: the launcher channel, how the window manager and the
//!   lock program are handed in (`--launcher-fd`)
//! - [`handing`]: the shell channel, how the connections of VictiDE's own
//!   scenes and of looks' scenes are handed in (`--shell-fd`)
//! - [`shell_ext`]: dialogs, toplevel icons, xdg-foreign, the system bell
//!
//! The seat lives in `input::seat`.

pub mod activation;
pub mod clients;
pub mod compositor;
pub mod cursor;
pub mod dmabuf;
pub mod fixes;
pub mod foreign;
pub mod frame_callbacks;
pub mod gamma;
pub mod handing;
pub mod idle;
pub mod keyboard_ext;
pub mod launcher;
mod layer;
pub mod limits;
pub mod lock;
pub mod materials;
pub mod output;
pub mod output_management;
pub mod output_power;
pub mod pointer_ext;
pub mod pointer_position;
pub(crate) mod popup;
pub mod screen_colour;
pub mod security;
pub mod selection;
pub mod shell_ext;
pub mod surface;
pub mod toplevel_management;
pub mod wm;
pub mod workspaces;
mod xdg;
