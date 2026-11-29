//! `xdg-activation-v1`: a client asks for one of its windows (or another
//! client's) to be activated, with a token.
//!
//! limen decides nothing about focus. A request with a token it accepts
//! reaches the window manager as `limen_window_v1.activation_requested`;
//! any other request makes the window urgent (`limen_window_v1.urgent`)
//! until it next gets keyboard focus.
//!
//! A token is accepted when the client that made it has keyboard focus and
//! made it with the serial of an input event of limen's seat no older than
//! the last keyboard enter (as when a launcher starts an app or a chat
//! opens a link), not while the session is locked, and it is used within
//! [`TOKEN_LIFETIME`]. Each token is good for one request. Tokens nobody
//! used are forgotten after their lifetime, and a client keeps at most
//! [`MAX_ACTIVATION_TOKENS`](super::limits::MAX_ACTIVATION_TOKENS).

use std::time::Duration;

use smithay::{
    delegate_xdg_activation,
    input::Seat,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    wayland::xdg_activation::{
        XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
    },
};

use crate::{Limen, protocol::wm::WindowRequest};

/// How long a token stays good.
pub const TOKEN_LIFETIME: Duration = Duration::from_secs(10);

/// Whether limen accepted a token when it was made; in its user data.
struct Accepted(bool);

impl XdgActivationHandler for Limen {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.activation_state
    }

    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        // The client that makes the token has the keyboard now (the serial
        // alone could be another client's: serials come from one global
        // counter), and the session is not locked.
        let focused_client = self
            .input
            .keyboard_focus
            .as_ref()
            .and_then(smithay::reexports::wayland_server::Resource::client)
            .map(|c| c.id());
        let has_keyboard = data.client_id.is_some() && data.client_id == focused_client;
        let accepted = !self.scene.lock.is_locked()
            && has_keyboard
            && data.serial.as_ref().is_some_and(|(serial, seat)| {
                Seat::<Limen>::from_resource(seat).as_ref() == Some(&self.seat)
                    && self
                        .seat
                        .get_keyboard()
                        .and_then(|k| k.last_enter())
                        .is_some_and(|enter| serial.is_no_older_than(&enter))
            });
        data.user_data.insert_if_missing(|| Accepted(accepted));
        // Tokens nobody used go after their lifetime, and a client keeps
        // a limited number (smithay keeps every token until it is used).
        self.activation_state
            .retain_tokens(|_, d| d.timestamp.elapsed() < TOKEN_LIFETIME);
        let mine = self
            .activation_state
            .tokens()
            .filter(|(_, d)| d.client_id.is_some() && d.client_id == data.client_id)
            .count();
        if mine >= super::limits::MAX_ACTIVATION_TOKENS {
            tracing::debug!("a client's activation tokens beyond the limit: refused");
            return false;
        }
        // Every other token is kept: a request with one limen does not
        // accept still makes the window urgent.
        true
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        let accepted = token_data.user_data.get::<Accepted>().is_some_and(|a| a.0)
            && token_data.timestamp.elapsed() < TOKEN_LIFETIME;
        self.activation_state.remove_token(&token);
        let Some(id) = self.scene.node_for_surface(&surface) else {
            return;
        };
        if accepted {
            tracing::debug!(?id, "activation requested");
            self.wm_window_request(id, WindowRequest::Activate);
            return;
        }
        // Not accepted: the window asks for attention, unless it has the
        // keyboard already.
        let focused = self.input.keyboard_focus.as_ref() == Some(&surface);
        if let Some(node) = self.scene.node_mut(id)
            && !focused
        {
            tracing::debug!(?id, "activation refused, the window is urgent");
            node.urgent = true;
        }
    }
}

delegate_xdg_activation!(Limen);
