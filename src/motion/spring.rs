//! Damped springs of unit mass, solved exactly.
//!
//! A spring pulls a value towards its target with a force proportional to the
//! displacement (`stiffness`) and is slowed by a force proportional to the
//! velocity (`2 * damping_ratio * sqrt(stiffness)`). Each step uses the
//! closed-form solution of that equation, so the result does not depend on
//! how the time is cut into frames: one step of 100 ms lands where ten steps
//! of 10 ms do.

/// Spring parameters. Stiffness is in 1/s², the damping ratio has no unit
/// (1 is critical damping: the fastest motion without overshoot).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring {
    pub stiffness: f64,
    pub damping_ratio: f64,
}

impl Spring {
    /// limen's default motion: critically damped, settles a few hundred
    /// pixels in about a third of a second.
    pub const DEFAULT: Spring = Spring {
        stiffness: 800.0,
        damping_ratio: 1.0,
    };

    /// Advances a spring whose displacement from its target is `x` and whose
    /// velocity is `v` by `dt` seconds. Returns the new displacement and
    /// velocity.
    pub fn step(&self, x: f64, v: f64, dt: f64) -> (f64, f64) {
        if dt <= 0.0 {
            return (x, v);
        }
        let omega = self.stiffness.sqrt();
        let zeta = self.damping_ratio;
        if (zeta - 1.0).abs() < 1e-9 {
            // x(t) = (x0 + (v0 + ω x0) t) e^(-ωt)
            let b = v + omega * x;
            let e = (-omega * dt).exp();
            ((x + b * dt) * e, (v - omega * b * dt) * e)
        } else if zeta < 1.0 {
            // x(t) = e^(-ζωt) (x0 cos(ωd t) + (v0 + ζω x0) / ωd sin(ωd t))
            let omega_d = omega * (1.0 - zeta * zeta).sqrt();
            let a = zeta * omega;
            let b = (v + a * x) / omega_d;
            let e = (-a * dt).exp();
            let (sin, cos) = (omega_d * dt).sin_cos();
            let x_next = e * (x * cos + b * sin);
            let v_next = e * ((b * omega_d - a * x) * cos - (x * omega_d + a * b) * sin);
            (x_next, v_next)
        } else {
            // x(t) = c1 e^(r1 t) + c2 e^(r2 t)
            let root = (zeta * zeta - 1.0).sqrt();
            let r1 = -omega * (zeta - root);
            let r2 = -omega * (zeta + root);
            let c2 = (v - r1 * x) / (r2 - r1);
            let c1 = x - c2;
            let (e1, e2) = ((r1 * dt).exp(), (r2 * dt).exp());
            (c1 * e1 + c2 * e2, c1 * r1 * e1 + c2 * r2 * e2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT: f64 = 1.0 / 240.0;

    fn run(spring: Spring, mut x: f64, mut v: f64, steps: usize) -> Vec<(f64, f64)> {
        let mut out = Vec::with_capacity(steps);
        for _ in 0..steps {
            (x, v) = spring.step(x, v, DT);
            out.push((x, v));
        }
        out
    }

    #[test]
    fn critically_damped_settles_without_overshoot() {
        let path = run(Spring::DEFAULT, -500.0, 0.0, 240);
        // Never crosses the target: the displacement keeps its sign.
        assert!(path.iter().all(|(x, _)| *x <= 0.0), "overshoot");
        // Monotonic towards the target.
        assert!(path.windows(2).all(|w| w[1].0 >= w[0].0));
        // Within a tenth of a pixel after half a second.
        let (x, v) = path[119];
        assert!(x.abs() < 0.1 && v.abs() < 2.0, "not settled: {x} {v}");
    }

    #[test]
    fn underdamped_overshoots_and_overdamped_does_not() {
        let under = Spring {
            stiffness: 800.0,
            damping_ratio: 0.3,
        };
        assert!(run(under, -500.0, 0.0, 240).iter().any(|(x, _)| *x > 1.0));
        let over = Spring {
            stiffness: 800.0,
            damping_ratio: 2.0,
        };
        let path = run(over, -500.0, 0.0, 480);
        assert!(path.iter().all(|(x, _)| *x <= 0.0));
        assert!(path.last().unwrap().0.abs() < 1.0);
    }

    #[test]
    fn steps_do_not_depend_on_the_frame_rate() {
        for zeta in [0.4, 1.0, 1.6] {
            let spring = Spring {
                stiffness: 500.0,
                damping_ratio: zeta,
            };
            let one = spring.step(-300.0, 120.0, 0.1);
            let (mut x, mut v) = (-300.0, 120.0);
            for _ in 0..10 {
                (x, v) = spring.step(x, v, 0.01);
            }
            assert!((one.0 - x).abs() < 1e-9, "{zeta}: {} vs {x}", one.0);
            assert!((one.1 - v).abs() < 1e-9, "{zeta}: {} vs {v}", one.1);
        }
    }

    #[test]
    fn velocity_is_the_derivative_of_position() {
        for zeta in [0.4, 1.0, 1.6] {
            let spring = Spring {
                stiffness: 600.0,
                damping_ratio: zeta,
            };
            let h = 1e-6;
            let (x0, v0) = spring.step(-200.0, 50.0, 0.05);
            let (x1, _) = spring.step(x0, v0, h);
            let numeric = (x1 - x0) / h;
            assert!((numeric - v0).abs() < 1e-2, "{zeta}: {numeric} vs {v0}");
        }
    }
}
