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

impl ModeRequest {
    /// The compositor's request (`backend::ModeRequest`): `Preferred` is
    /// the default choice (`None`), a size keeps its refresh rate.
    pub fn from_backend(request: crate::backend::ModeRequest) -> Option<Self> {
        match request {
            crate::backend::ModeRequest::Preferred => None,
            crate::backend::ModeRequest::Size {
                width,
                height,
                refresh_mhz,
            } => Some(Self {
                size: (
                    u16::try_from(width).unwrap_or(u16::MAX),
                    u16::try_from(height).unwrap_or(u16::MAX),
                ),
                refresh_hz: refresh_mhz.map(|mhz| f64::from(mhz) / 1000.0),
            }),
        }
    }

    /// As the compositor's request (a command-line pin).
    pub fn to_backend(self) -> crate::backend::ModeRequest {
        crate::backend::ModeRequest::Size {
            width: u32::from(self.size.0),
            height: u32::from(self.size.1),
            refresh_mhz: self.refresh_hz.map(|hz| (hz * 1000.0).round() as u32),
        }
    }
}

/// The mode an output starts with: `--drm-mode` (a pin of every output),
/// else its `[[output]] mode`, else `None` (the default choice). It is the
/// request the compositor makes right after (`output::management`), so the
/// first modeset already has the configured mode and the compositor's
/// request then changes nothing.
pub fn start_request(
    pin: Option<ModeRequest>,
    config: Option<&victi_config::OutputConfig>,
) -> Option<ModeRequest> {
    pin.or_else(|| {
        config
            .and_then(|c| c.mode.as_ref())
            .and_then(|m| ModeRequest::from_backend(crate::output::management::mode_from_config(m)))
    })
}

/// For the log: what was asked, what was taken and what else that size
/// offers (`1920x1080@239.757 (asked 1920x1080@240, of 60.000 144.001
/// 239.757)`).
pub fn describe_choice(modes: &[ModeInfo], request: Option<ModeRequest>, chosen: usize) -> String {
    let m = modes[chosen];
    let hz = |mhz: u32| format!("{:.3}", f64::from(mhz) / 1000.0);
    let asked = match request {
        None => "the default".to_string(),
        Some(r) => match r.refresh_hz {
            Some(f) => format!("{}x{}@{f}", r.size.0, r.size.1),
            None => format!("{}x{} at its fastest", r.size.0, r.size.1),
        },
    };
    let mut same: Vec<u32> = modes
        .iter()
        .filter(|o| o.size == m.size && !o.interlaced)
        .map(|o| o.refresh_mhz)
        .collect();
    same.sort_unstable();
    same.dedup();
    format!(
        "{}x{}@{} (asked {asked}, of {})",
        m.size.0,
        m.size.1,
        hz(m.refresh_mhz),
        same.into_iter().map(hz).collect::<Vec<_>>().join(" ")
    )
}

/// Whether `modes` has a mode of the requested size (a `None` request, the
/// default choice, is always there if any mode is).
pub fn has_size(modes: &[ModeInfo], request: Option<ModeRequest>) -> bool {
    match request {
        None => !modes.is_empty(),
        Some(r) => modes.iter().any(|m| m.size == r.size),
    }
}

/// The modes a connector offers to clients (`wlr-output-management`), as
/// indices into `modes`: the progressive ones (every one if there are only
/// interlaced modes), one per size and refresh rate, in the connector's
/// order (DRM lists modes of the same size and rate with other timings).
pub fn offered(modes: &[ModeInfo]) -> Vec<usize> {
    let any_progressive = modes.iter().any(|m| !m.interlaced);
    let mut seen: Vec<((u16, u16), u32)> = Vec::new();
    let mut out = Vec::new();
    for (i, m) in modes.iter().enumerate() {
        if any_progressive && m.interlaced {
            continue;
        }
        if seen.contains(&(m.size, m.refresh_mhz)) {
            continue;
        }
        seen.push((m.size, m.refresh_mhz));
        out.push(i);
    }
    out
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
    fn maps_the_compositors_requests() {
        use crate::backend::ModeRequest as Backend;
        assert_eq!(ModeRequest::from_backend(Backend::Preferred), None);
        let size = Backend::Size {
            width: 2560,
            height: 1440,
            refresh_mhz: Some(143_912),
        };
        let r = ModeRequest::from_backend(size).unwrap();
        assert_eq!(r.size, (2560, 1440));
        assert!((r.refresh_hz.unwrap() - 143.912).abs() < 1e-9);
        assert_eq!(r.to_backend(), size);
        let fastest = Backend::Size {
            width: 1920,
            height: 1080,
            refresh_mhz: None,
        };
        assert_eq!(
            ModeRequest::from_backend(fastest).unwrap().to_backend(),
            fastest
        );
        // The same choice as the command line's `--drm-mode`.
        let modes = [
            mode(2560, 1440, 59_951, true),
            mode(2560, 1440, 143_912, false),
            mode(1920, 1080, 60_000, false),
        ];
        assert_eq!(choose_mode(&modes, Some(r)), Some(1));
        assert_eq!(
            choose_mode(&modes, ModeRequest::from_backend(Backend::Preferred)),
            Some(0)
        );
        assert!(has_size(&modes, Some(r)));
        assert!(has_size(&modes, None));
        assert!(!has_size(&modes, "800x600".parse().ok()));
        assert!(!has_size(&[], None));
    }

    /// The 1920x1080 modes of a fast monitor, with several timings per
    /// nominal rate (as EDIDs list them): 60 Hz CEA and 59.94, 120, 144,
    /// and 240 Hz twice, one of them exactly 240.
    fn fast_monitor() -> Vec<ModeInfo> {
        vec![
            mode(1920, 1080, 60_000, true),
            mode(1920, 1080, 59_940, false),
            mode(1920, 1080, 239_757, false),
            mode(1920, 1080, 144_001, false),
            mode(1920, 1080, 240_000, false),
            mode(1920, 1080, 119_982, false),
            mode(1280, 720, 60_000, false),
        ]
    }

    #[test]
    fn the_configured_mode_is_the_first_one() {
        let modes = fast_monitor();
        let config = |mode: &str| victi_config::OutputConfig {
            name: Some("HDMI-A-1".into()),
            mode: Some(mode.parse().unwrap()),
            ..Default::default()
        };
        // `[[output]] mode = "1920x1080@240"`: exactly 240, not 239.757.
        let c = config("1920x1080@240");
        let start = start_request(None, Some(&c));
        assert_eq!(choose_mode(&modes, start), Some(4));
        // The compositor's request afterwards picks the same mode: no
        // second modeset.
        let later = ModeRequest::from_backend(crate::output::management::mode_from_config(
            c.mode.as_ref().unwrap(),
        ));
        assert_eq!(later, start);
        // 239.76 asked: that one.
        let c = config("1920x1080@239.76");
        assert_eq!(choose_mode(&modes, start_request(None, Some(&c))), Some(2));
        // `--drm-mode` wins over the file.
        let pin = "1280x720".parse().ok();
        assert_eq!(choose_mode(&modes, start_request(pin, Some(&c))), Some(6));
        // No entry, or one without a mode: the default (the preferred 60).
        assert_eq!(start_request(None, None), None);
        let no_mode = victi_config::OutputConfig::default();
        assert_eq!(start_request(None, Some(&no_mode)), None);
        assert_eq!(choose_mode(&modes, None), Some(0));
        assert_eq!(
            describe_choice(
                &modes,
                start_request(None, Some(&config("1920x1080@240"))),
                4
            ),
            "1920x1080@240.000 (asked 1920x1080@240, of 59.940 60.000 119.982 144.001 \
             239.757 240.000)"
        );
    }

    #[test]
    fn offers_each_mode_once() {
        let mut interlaced = mode(1920, 1080, 60_000, false);
        interlaced.interlaced = true;
        let modes = [
            mode(1920, 1080, 60_000, true),
            interlaced,
            mode(1920, 1080, 60_000, false),
            mode(1920, 1080, 50_000, false),
            mode(1280, 720, 60_000, false),
        ];
        assert_eq!(offered(&modes), vec![0, 3, 4]);
        assert_eq!(offered(&[interlaced]), vec![0]);
        assert!(offered(&[]).is_empty());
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
