//! Timed motion along a CSS-style cubic Bézier easing curve.

use std::time::Duration;

/// A cubic Bézier from (0, 0) to (1, 1) with control points (x1, y1) and
/// (x2, y2), as in CSS `cubic-bezier()`. x1 and x2 are within 0..=1, which
/// makes x a monotonic function of the curve parameter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CubicBezier {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
}

impl CubicBezier {
    pub const LINEAR: CubicBezier = CubicBezier {
        x1: 0.0,
        y1: 0.0,
        x2: 1.0,
        y2: 1.0,
    };

    fn coordinate(a1: f64, a2: f64, t: f64) -> f64 {
        let u = 1.0 - t;
        3.0 * u * u * t * a1 + 3.0 * u * t * t * a2 + t * t * t
    }

    fn slope(a1: f64, a2: f64, t: f64) -> f64 {
        let u = 1.0 - t;
        3.0 * u * u * a1 + 6.0 * u * t * (a2 - a1) + 3.0 * t * t * (1.0 - a2)
    }

    /// The eased progress for a time progress `x` in 0..=1.
    pub fn ease(&self, x: f64) -> f64 {
        if x <= 0.0 {
            return 0.0;
        }
        if x >= 1.0 {
            return 1.0;
        }
        // Newton's method first, bisection if the slope is too flat.
        let mut t = x;
        for _ in 0..8 {
            let error = Self::coordinate(self.x1, self.x2, t) - x;
            if error.abs() < 1e-9 {
                return Self::coordinate(self.y1, self.y2, t);
            }
            let slope = Self::slope(self.x1, self.x2, t);
            if slope.abs() < 1e-6 {
                break;
            }
            t = (t - error / slope).clamp(0.0, 1.0);
        }
        let (mut low, mut high) = (0.0, 1.0);
        t = x;
        for _ in 0..60 {
            let value = Self::coordinate(self.x1, self.x2, t);
            if (value - x).abs() < 1e-9 {
                break;
            }
            if value < x {
                low = t;
            } else {
                high = t;
            }
            t = (low + high) / 2.0;
        }
        Self::coordinate(self.y1, self.y2, t)
    }

    /// d(ease)/dx, numerically.
    pub fn ease_slope(&self, x: f64) -> f64 {
        let h = 1e-4;
        let (a, b) = ((x - h).max(0.0), (x + h).min(1.0));
        if b <= a {
            return 0.0;
        }
        (self.ease(b) - self.ease(a)) / (b - a)
    }
}

/// Timed motion: a duration and an easing curve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timed {
    pub duration: Duration,
    pub curve: CubicBezier,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_is_identity() {
        for i in 0..=10 {
            let x = f64::from(i) / 10.0;
            assert!((CubicBezier::LINEAR.ease(x) - x).abs() < 1e-6);
        }
    }

    #[test]
    fn ease_in_out_is_symmetric_and_monotonic() {
        let curve = CubicBezier {
            x1: 0.42,
            y1: 0.0,
            x2: 0.58,
            y2: 1.0,
        };
        assert!((curve.ease(0.5) - 0.5).abs() < 1e-6);
        assert!((curve.ease(0.25) + curve.ease(0.75) - 1.0).abs() < 1e-6);
        let mut last = 0.0;
        for i in 1..=100 {
            let y = curve.ease(f64::from(i) / 100.0);
            assert!(y >= last);
            last = y;
        }
        assert_eq!(curve.ease(1.0), 1.0);
    }
}
