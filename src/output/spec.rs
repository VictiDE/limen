//! Headless outputs as the command line and tests describe them.
//!
//! `--outputs "1280x720,1920x1080@1.5+1280+0"` (or `--output SPEC`,
//! repeated) makes one headless output per spec:
//!
//! ```text
//! WIDTHxHEIGHT[@SCALE][+X+Y][:key=value]...
//! ```
//!
//! with the keys `hz` (refresh rate, default 60), `transform` (`normal`,
//! `90`, `180`, `270`, `flipped`, `flipped-90`, ...), `name` (default
//! `HEADLESS-N`), `make`, `model` and `serial` (what the window manager is
//! told as the monitor's identity). What a spec gives wins over
//! `limen.toml`, as command-line flags do.

use smithay::utils::Transform;

/// One headless output.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OutputSpec {
    /// The mode in pixels.
    pub size: (u32, u32),
    /// Millihertz.
    pub refresh_mhz: Option<u32>,
    pub scale: Option<f64>,
    pub position: Option<(i32, i32)>,
    pub transform: Option<Transform>,
    pub name: Option<String>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
}

impl OutputSpec {
    pub fn with_size(size: (u32, u32)) -> Self {
        Self {
            size,
            ..Self::default()
        }
    }
}

impl std::str::FromStr for OutputSpec {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad = |why: &str| {
            format!(
                "{s:?} is not an output ({why}; expected WIDTHxHEIGHT[@SCALE][+X+Y][:key=value]..., \
                 e.g. 1920x1080@1.5+1280+0:hz=144)"
            )
        };
        let mut parts = s.split(':');
        let head = parts.next().unwrap_or_default();
        // WIDTHxHEIGHT, then @SCALE and +X+Y in that order.
        let size_end = head.find(['@', '+']).unwrap_or(head.len());
        let size = crate::state::parse_size(&head[..size_end]).map_err(|_| bad("no size"))?;
        let mut spec = OutputSpec::with_size(size);
        let mut rest = &head[size_end..];
        if let Some(after) = rest.strip_prefix('@') {
            let end = after.find('+').unwrap_or(after.len());
            let scale: f64 = after[..end]
                .parse()
                .map_err(|_| bad("the scale is not a number"))?;
            if !(0.25..=8.0).contains(&scale) {
                return Err(bad("the scale is out of range (0.25 to 8)"));
            }
            spec.scale = Some(scale);
            rest = &after[end..];
        }
        if let Some(after) = rest.strip_prefix('+') {
            // +X+Y; either may be negative (+-100+0).
            let (x, y) = after
                .split_once('+')
                .ok_or_else(|| bad("a position is +X+Y"))?;
            let x: i32 = x
                .parse()
                .map_err(|_| bad("the x position is not a number"))?;
            let y: i32 = y
                .parse()
                .map_err(|_| bad("the y position is not a number"))?;
            spec.position = Some((x, y));
            rest = "";
        }
        if !rest.is_empty() {
            return Err(bad("unexpected text after the size"));
        }
        for part in parts {
            let (key, value) = part
                .split_once('=')
                .ok_or_else(|| bad("options are key=value"))?;
            match key {
                "hz" => {
                    let hz: f64 = value.parse().map_err(|_| bad("hz is not a number"))?;
                    if !(1.0..=1000.0).contains(&hz) {
                        return Err(bad("hz is out of range (1 to 1000)"));
                    }
                    spec.refresh_mhz = Some((hz * 1000.0).round() as u32);
                }
                "transform" => spec.transform = Some(super::parse_transform(value)?),
                "name" if !value.is_empty() => spec.name = Some(value.to_string()),
                "make" => spec.make = Some(value.to_string()),
                "model" => spec.model = Some(value.to_string()),
                "serial" => spec.serial = Some(value.to_string()),
                _ => return Err(bad(&format!("unknown option {key:?}"))),
            }
        }
        Ok(spec)
    }
}

/// Parses a comma-separated list of output specs.
pub fn parse_list(s: &str) -> Result<Vec<OutputSpec>, String> {
    let specs = s
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .map(|p| p.trim().parse())
        .collect::<Result<Vec<_>, _>>()?;
    if specs.is_empty() {
        return Err(format!("{s:?} names no output"));
    }
    Ok(specs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sizes_scales_positions_and_options() {
        let specs = parse_list("1280x720,1920x1080@1.5+1280+0,800x600+-800+-20:hz=144:transform=90:name=DP-3:make=Acme:model=Panel:serial=42").unwrap();
        assert_eq!(specs[0], OutputSpec::with_size((1280, 720)));
        assert_eq!(specs[1].size, (1920, 1080));
        assert_eq!(specs[1].scale, Some(1.5));
        assert_eq!(specs[1].position, Some((1280, 0)));
        let s = &specs[2];
        assert_eq!(s.position, Some((-800, -20)));
        assert_eq!(s.refresh_mhz, Some(144_000));
        assert_eq!(s.transform, Some(Transform::_90));
        assert_eq!(s.name.as_deref(), Some("DP-3"));
        assert_eq!(
            (s.make.as_deref(), s.model.as_deref(), s.serial.as_deref()),
            (Some("Acme"), Some("Panel"), Some("42"))
        );
        assert_eq!("640x480@2".parse::<OutputSpec>().unwrap().scale, Some(2.0));
    }

    #[test]
    fn rejects_what_is_not_an_output() {
        for bad in [
            "",
            "1280",
            "0x720",
            "1280x720@",
            "1280x720@0",
            "1280x720+5",
            "1280x720+a+b",
            "1280x720:hz",
            "1280x720:hz=0",
            "1280x720:frob=1",
            "1280x720:transform=45",
            "1280x720 junk",
        ] {
            assert!(parse_list(bad).is_err(), "{bad:?}");
        }
    }
}
