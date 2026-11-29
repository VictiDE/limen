//! The window's size and scale, and the nested output's mode (pure).
//!
//! The host configures the toplevel in logical pixels; that size is the
//! nested output's logical size. The host's preferred scale (fractional
//! through `wp_fractional_scale_v1`, which needs `wp_viewporter` to say
//! the logical size of a buffer at a fractional scale; else the integer
//! `wl_surface.preferred_buffer_scale`) is the nested output's scale, and
//! the buffers limen hands the host are `round(logical × scale)` pixels:
//! one buffer pixel per pixel on the host's screen.

use smithay::output::Scale;

/// The host's scale for the window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HostScale {
    /// `wl_surface.set_buffer_scale`.
    Integer(i32),
    /// A fractional scale through `wp_viewport.set_destination`.
    Fractional(f64),
}

impl Default for HostScale {
    fn default() -> Self {
        Self::Integer(1)
    }
}

impl HostScale {
    pub fn value(self) -> f64 {
        match self {
            Self::Integer(n) => f64::from(n),
            Self::Fractional(s) => s,
        }
    }

    /// The nested output's scale.
    pub fn output_scale(self) -> Scale {
        match self {
            Self::Integer(n) => Scale::Integer(n),
            Self::Fractional(s) => Scale::Fractional(s),
        }
    }

    /// The scale from what the host said: a fractional preference (in
    /// 120ths, as `wp_fractional_scale_v1.preferred_scale` sends it) wins
    /// when the window can use one, then the preferred integer buffer scale.
    pub fn choose(fractional_120: Option<u32>, buffer_scale: Option<i32>) -> Self {
        match (fractional_120, buffer_scale) {
            (Some(v), _) if v > 0 && v % 120 == 0 => Self::Integer((v / 120) as i32),
            (Some(v), _) if v > 0 => Self::Fractional(f64::from(v) / 120.0),
            (_, Some(n)) if n > 0 => Self::Integer(n),
            _ => Self::Integer(1),
        }
    }
}

/// The window's logical size and scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    pub logical: (i32, i32),
    pub scale: HostScale,
}

impl Geometry {
    /// The buffer size: `round(logical × scale)` (rounded half away from
    /// zero, as `wp_fractional_scale_v1` says), at least 1.
    pub fn physical(&self) -> (u32, u32) {
        let s = self.scale.value();
        let px = |v: i32| ((f64::from(v) * s).round() as i64).max(1) as u32;
        (px(self.logical.0), px(self.logical.1))
    }
}

/// The size to take after `xdg_toplevel.configure`: the host's, or where
/// it leaves a dimension to the client (0), the current one, else the
/// default (`--size`), but no larger than the bounds the host gave
/// (`configure_bounds`: the screen's area, say), if any.
pub fn configured_size(
    configure: (i32, i32),
    current: Option<(i32, i32)>,
    default: (u32, u32),
    bounds: Option<(i32, i32)>,
) -> (i32, i32) {
    let pick = |asked: i32, current: Option<i32>, default: u32, bound: Option<i32>| {
        if asked > 0 {
            return asked;
        }
        let size = current.unwrap_or(default.min(i32::MAX as u32) as i32);
        match bound {
            Some(b) if b > 0 => size.min(b),
            _ => size,
        }
        .max(1)
    };
    (
        pick(
            configure.0,
            current.map(|c| c.0),
            default.0,
            bounds.map(|b| b.0),
        ),
        pick(
            configure.1,
            current.map(|c| c.1),
            default.1,
            bounds.map(|b| b.1),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_scale_is_chosen_from_what_it_said() {
        assert_eq!(HostScale::choose(None, None), HostScale::Integer(1));
        assert_eq!(HostScale::choose(None, Some(2)), HostScale::Integer(2));
        assert_eq!(
            HostScale::choose(Some(180), Some(2)),
            HostScale::Fractional(1.5)
        );
        assert_eq!(HostScale::choose(Some(240), None), HostScale::Integer(2));
        assert_eq!(HostScale::choose(Some(0), Some(3)), HostScale::Integer(3));
        assert!(matches!(
            HostScale::Fractional(1.25).output_scale(),
            Scale::Fractional(s) if s == 1.25
        ));
    }

    #[test]
    fn buffers_have_one_pixel_per_host_pixel() {
        let g = |w, h, scale| {
            Geometry {
                logical: (w, h),
                scale,
            }
            .physical()
        };
        assert_eq!(g(1280, 720, HostScale::Integer(1)), (1280, 720));
        assert_eq!(g(640, 360, HostScale::Integer(2)), (1280, 720));
        assert_eq!(g(1001, 667, HostScale::Fractional(1.5)), (1502, 1001));
        assert_eq!(g(1, 1, HostScale::Fractional(0.5)), (1, 1));
        // 120ths: 1.25 exactly.
        assert_eq!(
            g(1366, 768, HostScale::choose(Some(150), None)),
            (1708, 960)
        );
    }

    #[test]
    fn a_zero_dimension_is_left_to_limen() {
        let d = (1280, 720);
        assert_eq!(configured_size((800, 600), None, d, None), (800, 600));
        assert_eq!(configured_size((0, 0), None, d, None), (1280, 720));
        assert_eq!(
            configured_size((0, 0), Some((640, 480)), d, None),
            (640, 480)
        );
        assert_eq!(
            configured_size((900, 0), Some((640, 480)), d, None),
            (900, 480)
        );
        // Within the host's bounds; a size the host asks for is taken.
        assert_eq!(
            configured_size((0, 0), None, d, Some((853, 450))),
            (853, 450)
        );
        assert_eq!(configured_size((0, 0), None, d, Some((0, 0))), (1280, 720));
        assert_eq!(
            configured_size((2000, 0), None, d, Some((853, 450))),
            (2000, 450)
        );
    }
}
