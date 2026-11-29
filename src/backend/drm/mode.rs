//! Mode choice for a connector.
//!
//! Without a request the connector's preferred mode is taken (the one the
//! monitor's EDID marks), else the largest mode with the highest refresh
//! rate. A [`ModeRequest`] (from the command line now, from settings later)
//! picks a size and optionally a refresh rate; the closest refresh rate of
//! that size wins.

use std::str::FromStr;

/// What the choice looks at in a mode. A plain copy of the parts of
/// `drm::control::Mode` that matter, so the choice can be tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    pub size: (u16, u16),
    /// Refresh rate in millihertz, computed from the timings.
    pub refresh_mhz: u32,
    pub preferred: bool,
    pub interlaced: bool,
}

impl ModeInfo {
    pub fn from_drm(mode: &smithay::reexports::drm::control::Mode) -> Self {
        use smithay::reexports::drm::control::{ModeFlags, ModeTypeFlags};
        Self {
            size: mode.size(),
            refresh_mhz: refresh_mhz(mode),
            preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
            interlaced: mode.flags().contains(ModeFlags::INTERLACE),
        }
    }
}

/// The refresh rate of a mode in millihertz, from its pixel clock and
/// totals (`vrefresh` is rounded to whole hertz).
pub fn refresh_mhz(mode: &smithay::reexports::drm::control::Mode) -> u32 {
    use smithay::reexports::drm::control::ModeFlags;
    let (_, _, htotal) = mode.hsync();
    let (_, _, vtotal) = mode.vsync();
    let flags = mode.flags();
    refresh_from_timings(
        mode.clock(),
        htotal,
        vtotal,
        flags.contains(ModeFlags::INTERLACE),
        flags.contains(ModeFlags::DBLSCAN),
        mode.vscan(),
    )
    .unwrap_or(mode.vrefresh() * 1000)
}

/// Refresh rate in millihertz from a pixel clock in kHz and totals, as the
/// kernel's `drm_mode_vrefresh` computes it, but without rounding.
pub fn refresh_from_timings(
    clock_khz: u32,
    htotal: u16,
    vtotal: u16,
    interlace: bool,
    dblscan: bool,
    vscan: u16,
) -> Option<u32> {
    if htotal == 0 || vtotal == 0 {
        return None;
    }
    let mut num = u64::from(clock_khz) * 1_000_000;
    let mut den = u64::from(htotal) * u64::from(vtotal);
    if interlace {
        num *= 2;
    }
    if dblscan {
        den *= 2;
    }
    if vscan > 1 {
        den *= u64::from(vscan);
    }
    Some(((num + den / 2) / den) as u32)
}

/// A requested mode: `WIDTHxHEIGHT` or `WIDTHxHEIGHT@HZ`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModeRequest {
    pub size: (u16, u16),
    pub refresh_hz: Option<f64>,
}

impl FromStr for ModeRequest {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || format!("{s:?} is not a mode (expected WIDTHxHEIGHT or WIDTHxHEIGHT@HZ)");
        let (size, refresh) = match s.split_once('@') {
            Some((size, hz)) => (size, Some(hz.parse::<f64>().map_err(|_| bad())?)),
            None => (s, None),
        };
        let (w, h) = size.split_once('x').ok_or_else(bad)?;
        let size = (
            w.parse::<u16>().map_err(|_| bad())?,
            h.parse::<u16>().map_err(|_| bad())?,
        );
        if size.0 == 0 || size.1 == 0 || refresh.is_some_and(|r| r.is_nan() || r <= 0.0) {
            return Err(bad());
        }
        Ok(Self {
            size,
            refresh_hz: refresh,
        })
    }
}

/// Index of the mode to use in `modes`.
///
/// With a request: the modes of that size, the refresh rate closest to the
/// requested one (or the highest); if no mode has that size, the request is
/// ignored with a warning and the default choice applies. Interlaced modes
/// are used only if nothing else exists.
pub fn choose_mode(modes: &[ModeInfo], request: Option<ModeRequest>) -> Option<usize> {
    let progressive: Vec<usize> = (0..modes.len()).filter(|&i| !modes[i].interlaced).collect();
    let pool: Vec<usize> = if progressive.is_empty() {
        (0..modes.len()).collect()
    } else {
        progressive
    };
    if pool.is_empty() {
        return None;
    }

    if let Some(request) = request {
        let sized: Vec<usize> = pool
            .iter()
            .copied()
            .filter(|&i| modes[i].size == request.size)
            .collect();
        if !sized.is_empty() {
            let pick = match request.refresh_hz {
                Some(hz) => {
                    let wanted = hz * 1000.0;
                    sized.iter().copied().min_by(|&a, &b| {
                        let da = (f64::from(modes[a].refresh_mhz) - wanted).abs();
                        let db = (f64::from(modes[b].refresh_mhz) - wanted).abs();
                        da.total_cmp(&db)
                    })
                }
                None => sized.iter().copied().max_by_key(|&i| modes[i].refresh_mhz),
            };
            return pick;
        }
        tracing::warn!(
            "no mode {}x{} on this connector; using the default mode",
            request.size.0,
            request.size.1
        );
    }

    // The preferred mode, at its highest refresh rate (some monitors mark
    // several modes of one size, or the 60 Hz one of a faster panel).
    if let Some(&preferred) = pool.iter().find(|&&i| modes[i].preferred) {
        let size = modes[preferred].size;
        return pool
            .iter()
            .copied()
            .filter(|&i| modes[i].size == size && modes[i].preferred)
            .max_by_key(|&i| modes[i].refresh_mhz);
    }
    pool.iter().copied().max_by_key(|&i| {
        let (w, h) = modes[i].size;
        (u32::from(w) * u32::from(h), modes[i].refresh_mhz)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(w: u16, h: u16, hz: u32, preferred: bool) -> ModeInfo {
        ModeInfo {
            size: (w, h),
            refresh_mhz: hz,
            preferred,
            interlaced: false,
        }
    }

    #[test]
    fn computes_refresh_from_timings() {
        // CEA 1920x1080@60: 148.5 MHz, 2200 x 1125.
        assert_eq!(
            refresh_from_timings(148_500, 2200, 1125, false, false, 0),
            Some(60_000)
        );
        // 59.94 Hz variant: 148.352 MHz.
        assert_eq!(
            refresh_from_timings(148_352, 2200, 1125, false, false, 0),
            Some(59_940)
        );
        assert_eq!(
            refresh_from_timings(74_250, 2200, 1125, true, false, 0),
            Some(60_000)
        );
        assert_eq!(refresh_from_timings(1, 0, 1125, false, false, 0), None);
    }

    #[test]
    fn prefers_the_preferred_mode() {
        let modes = [
            mode(3840, 2160, 30_000, false),
            mode(1920, 1080, 60_000, true),
            mode(1920, 1080, 59_940, false),
            mode(1280, 720, 60_000, false),
        ];
        assert_eq!(choose_mode(&modes, None), Some(1));
    }

    #[test]
    fn without_a_preferred_mode_takes_the_largest_fastest() {
        let modes = [
            mode(1920, 1080, 60_000, false),
            mode(2560, 1440, 59_951, false),
            mode(2560, 1440, 143_912, false),
            mode(1280, 720, 60_000, false),
        ];
        assert_eq!(choose_mode(&modes, None), Some(2));
    }

    #[test]
    fn honours_a_request() {
        let modes = [
            mode(1920, 1080, 60_000, true),
            mode(1920, 1080, 50_000, false),
            mode(1920, 1080, 120_000, false),
            mode(1280, 720, 60_000, false),
        ];
        let req = |s: &str| Some(s.parse::<ModeRequest>().unwrap());
        assert_eq!(choose_mode(&modes, req("1280x720")), Some(3));
        assert_eq!(choose_mode(&modes, req("1920x1080@50")), Some(1));
        assert_eq!(choose_mode(&modes, req("1920x1080@59.94")), Some(0));
        assert_eq!(choose_mode(&modes, req("1920x1080")), Some(2));
        // Not there: the default.
        assert_eq!(choose_mode(&modes, req("800x600")), Some(0));
    }

    #[test]
    fn avoids_interlaced_modes() {
        let mut interlaced = mode(1920, 1080, 60_000, true);
        interlaced.interlaced = true;
        let modes = [interlaced, mode(1280, 720, 60_000, false)];
        assert_eq!(choose_mode(&modes, None), Some(1));
        assert_eq!(choose_mode(&[interlaced], None), Some(0));
        assert_eq!(choose_mode(&[], None), None);
    }

    #[test]
    fn parses_requests() {
        assert_eq!(
            "2560x1440@143.9".parse::<ModeRequest>(),
            Ok(ModeRequest {
                size: (2560, 1440),
                refresh_hz: Some(143.9)
            })
        );
        assert!("2560x1440@".parse::<ModeRequest>().is_err());
        assert!("0x1440".parse::<ModeRequest>().is_err());
        assert!("2560".parse::<ModeRequest>().is_err());
        assert!("1920x1080@-5".parse::<ModeRequest>().is_err());
    }
}
