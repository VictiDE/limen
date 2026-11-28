//! wl_output (with xdg-output) and wp_presentation.

use smithay::{delegate_output, delegate_presentation, wayland::output::OutputHandler};

use crate::Limen;

impl OutputHandler for Limen {}

delegate_output!(Limen);
delegate_presentation!(Limen);
