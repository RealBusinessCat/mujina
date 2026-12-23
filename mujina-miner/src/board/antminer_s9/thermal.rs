// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! Thermal safety rail and temperature-driven fan control.
//!
//! Two independent mechanisms protect the hardware:
//!
//! - [`ThermalGuard`] runs inside every chain's hash loop. Each sensor
//!   reading goes through it, and it trips (the loop then stops work,
//!   turns the DC-DC converter off and forces the fans to 100 %) when the
//!   ASIC die or the PCB reaches its cutoff, or when the sensor fails to
//!   answer several times in a row. Hashing blind is never allowed.
//! - [`FanController`] runs in the board monitor. It is a proportional-
//!   integral loop that steers fan duty toward a target die temperature,
//!   never dropping below a floor while hashboards are powered.
//!
//! Both are pure state machines so the policy can be tested without
//! hardware.

use std::fmt;

use super::sensor::Temperature;

/// Default hard cutoff for the ASIC die (remote diode), Celsius.
pub const DEFAULT_DIE_CUTOFF_C: f32 = 85.0;
/// Default hard cutoff for the hashboard PCB (sensor die), Celsius.
pub const DEFAULT_PCB_CUTOFF_C: f32 = 75.0;
/// Consecutive failed sensor reads that trip the guard.
pub const DEFAULT_MAX_READ_FAILURES: u32 = 5;

/// Limits enforced by [`ThermalGuard`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThermalLimits {
    pub die_cutoff_c: f32,
    pub pcb_cutoff_c: f32,
    pub max_read_failures: u32,
}

impl Default for ThermalLimits {
    fn default() -> Self {
        Self {
            die_cutoff_c: DEFAULT_DIE_CUTOFF_C,
            pcb_cutoff_c: DEFAULT_PCB_CUTOFF_C,
            max_read_failures: DEFAULT_MAX_READ_FAILURES,
        }
    }
}

/// Why a chain was shut down.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TripReason {
    DieOverTemp { celsius: f32, limit: f32 },
    PcbOverTemp { celsius: f32, limit: f32 },
    SensorLost { failures: u32 },
}

impl fmt::Display for TripReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DieOverTemp { celsius, limit } => {
                write!(
                    f,
                    "ASIC die at {celsius:.1} C reached the {limit:.0} C cutoff"
                )
            }
            Self::PcbOverTemp { celsius, limit } => {
                write!(
                    f,
                    "hashboard PCB at {celsius:.1} C reached the {limit:.0} C cutoff"
                )
            }
            Self::SensorLost { failures } => write!(
                f,
                "temperature sensor failed {failures} reads in a row; refusing to hash without \
                 thermal protection"
            ),
        }
    }
}

/// Verdict on one sensor reading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThermalVerdict {
    /// Within limits.
    Ok,
    /// This read failed; `failures` in a row so far, still below the limit.
    ReadFailed { failures: u32 },
    /// Stops the chain now.
    Trip(TripReason),
}

/// Per-chain hard thermal cutoff.
#[derive(Debug, Clone)]
pub struct ThermalGuard {
    limits: ThermalLimits,
    failures: u32,
    tripped: Option<TripReason>,
}

impl ThermalGuard {
    pub fn new(limits: ThermalLimits) -> Self {
        Self {
            limits,
            failures: 0,
            tripped: None,
        }
    }

    pub fn limits(&self) -> ThermalLimits {
        self.limits
    }

    /// Feed one reading (`None` for a failed read). Once tripped the guard
    /// stays tripped.
    pub fn observe(&mut self, reading: Option<&Temperature>) -> ThermalVerdict {
        if let Some(reason) = self.tripped {
            return ThermalVerdict::Trip(reason);
        }
        let verdict = match reading.filter(|t| t.is_usable()) {
            None => {
                self.failures += 1;
                if self.failures >= self.limits.max_read_failures {
                    ThermalVerdict::Trip(TripReason::SensorLost {
                        failures: self.failures,
                    })
                } else {
                    ThermalVerdict::ReadFailed {
                        failures: self.failures,
                    }
                }
            }
            Some(t) => {
                self.failures = 0;
                match (t.die_c(), t.pcb_c()) {
                    (Some(c), _) if c >= self.limits.die_cutoff_c => {
                        ThermalVerdict::Trip(TripReason::DieOverTemp {
                            celsius: c,
                            limit: self.limits.die_cutoff_c,
                        })
                    }
                    (_, Some(c)) if c >= self.limits.pcb_cutoff_c => {
                        ThermalVerdict::Trip(TripReason::PcbOverTemp {
                            celsius: c,
                            limit: self.limits.pcb_cutoff_c,
                        })
                    }
                    _ => ThermalVerdict::Ok,
                }
            }
        };
        if let ThermalVerdict::Trip(reason) = verdict {
            self.tripped = Some(reason);
        }
        verdict
    }
}

/// Tuning of the closed-loop fan control.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FanCurve {
    /// Die temperature the loop steers toward.
    pub target_c: f32,
    /// Lowest duty while any hashboard is powered.
    pub min_pwm: u8,
    /// Highest duty.
    pub max_pwm: u8,
    /// Duty at the target with no accumulated correction.
    pub base_pwm: f32,
    /// Percent duty per degree above target.
    pub kp: f32,
    /// Percent duty per degree-second above target.
    pub ki: f32,
    /// Above `target_c + full_speed_margin_c` the fans go to `max_pwm`
    /// regardless of the loop.
    pub full_speed_margin_c: f32,
}

/// Default die target.
///
/// The die cutoff is 85 C and the loop forces full speed at 78 C, so 70 C
/// keeps a 15 C margin to the cutoff. A lower target (the former 65 C) sits
/// below what a three-chain S9 reaches even with the fans pegged, which
/// saturates the integrator at 100 % duty and burns ~12-14 W of fan power
/// for no thermal benefit.
pub const DEFAULT_TARGET_C: f32 = 70.0;

impl FanCurve {
    pub fn new(target_c: f32, min_pwm: u8) -> Self {
        Self {
            target_c,
            min_pwm,
            max_pwm: 100,
            // Gains and base duty suited to the S9's stock 12 cm fans.
            base_pwm: 70.0,
            kp: 5.0,
            ki: 0.3,
            full_speed_margin_c: 8.0,
        }
    }
}

/// Proportional-integral fan controller with anti-windup.
#[derive(Debug, Clone)]
pub struct FanController {
    curve: FanCurve,
    integral: f32,
    pwm: u8,
}

impl FanController {
    /// Starts at `initial_pwm` (the bring-up duty) until readings arrive.
    pub fn new(curve: FanCurve, initial_pwm: u8) -> Self {
        Self {
            curve,
            integral: 0.0,
            pwm: initial_pwm.clamp(curve.min_pwm, curve.max_pwm),
        }
    }

    pub fn curve(&self) -> FanCurve {
        self.curve
    }

    pub fn pwm(&self) -> u8 {
        self.pwm
    }

    /// Advance the loop by `dt_secs` with the hottest current die (or PCB,
    /// if the sensor has no die channel) temperature. Without a reading
    /// the duty holds.
    pub fn update(&mut self, hottest_c: Option<f32>, dt_secs: f32) -> u8 {
        let Some(t) = hottest_c else {
            return self.pwm;
        };
        let c = self.curve;
        let error = t - c.target_c;
        let (lo, hi) = (f32::from(c.min_pwm), f32::from(c.max_pwm));
        if error >= c.full_speed_margin_c {
            // Far too hot: full speed, and load the integral so the loop
            // comes down gently once the temperature recovers.
            self.integral = hi - c.base_pwm;
            self.pwm = c.max_pwm;
            return self.pwm;
        }
        // Anti-windup: the integral alone may not push past the limits.
        self.integral = (self.integral + c.ki * error * dt_secs.max(0.0))
            .clamp(lo - c.base_pwm, hi - c.base_pwm);
        let out = (c.base_pwm + c.kp * error + self.integral).clamp(lo, hi);
        self.pwm = out.round() as u8;
        self.pwm
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::antminer_s9::sensor::Measurement;

    fn reading(pcb: f32, die: f32) -> Temperature {
        Temperature {
            local: Measurement::Ok(pcb),
            remote: Measurement::Ok(die),
            die_estimated: false,
        }
    }

    #[test]
    fn guard_passes_normal_readings() {
        let mut g = ThermalGuard::new(ThermalLimits::default());
        assert_eq!(g.observe(Some(&reading(45.0, 70.0))), ThermalVerdict::Ok);
        assert_eq!(g.observe(Some(&reading(74.9, 84.9))), ThermalVerdict::Ok);
    }

    #[test]
    fn guard_trips_on_die_and_pcb_cutoffs() {
        let mut g = ThermalGuard::new(ThermalLimits::default());
        assert_eq!(
            g.observe(Some(&reading(50.0, 85.0))),
            ThermalVerdict::Trip(TripReason::DieOverTemp {
                celsius: 85.0,
                limit: 85.0
            })
        );
        // Latched: a cool reading afterwards does not clear it.
        assert!(matches!(
            g.observe(Some(&reading(30.0, 40.0))),
            ThermalVerdict::Trip(_)
        ));

        let mut g = ThermalGuard::new(ThermalLimits::default());
        assert!(matches!(
            g.observe(Some(&reading(75.0, 60.0))),
            ThermalVerdict::Trip(TripReason::PcbOverTemp { .. })
        ));
    }

    #[test]
    fn guard_uses_pcb_when_die_channel_is_missing() {
        let mut g = ThermalGuard::new(ThermalLimits::default());
        let local_only = Temperature {
            local: Measurement::Ok(76.0),
            remote: Measurement::NotPresent,
            die_estimated: false,
        };
        assert!(matches!(
            g.observe(Some(&local_only)),
            ThermalVerdict::Trip(TripReason::PcbOverTemp { .. })
        ));
    }

    #[test]
    fn guard_trips_after_consecutive_failures() {
        let mut g = ThermalGuard::new(ThermalLimits::default());
        for n in 1..5 {
            assert_eq!(g.observe(None), ThermalVerdict::ReadFailed { failures: n });
        }
        // A good reading resets the count.
        assert_eq!(g.observe(Some(&reading(40.0, 50.0))), ThermalVerdict::Ok);
        let unusable = Temperature {
            local: Measurement::Invalid,
            remote: Measurement::OpenCircuit,
            die_estimated: false,
        };
        for n in 1..5 {
            assert_eq!(
                g.observe(Some(&unusable)),
                ThermalVerdict::ReadFailed { failures: n }
            );
        }
        assert_eq!(
            g.observe(None),
            ThermalVerdict::Trip(TripReason::SensorLost { failures: 5 })
        );
        assert!(
            TripReason::SensorLost { failures: 5 }
                .to_string()
                .contains("5 reads")
        );
    }

    #[test]
    fn fan_holds_without_readings_and_respects_floor() {
        let mut f = FanController::new(FanCurve::new(65.0, 50), 70);
        assert_eq!(f.update(None, 2.0), 70);
        // Cold board: the loop backs off to the floor, never below.
        for _ in 0..100 {
            f.update(Some(30.0), 2.0);
        }
        assert_eq!(f.pwm(), 50);
    }

    #[test]
    fn fan_ramps_up_when_hot_and_settles() {
        let mut f = FanController::new(FanCurve::new(65.0, 50), 50);
        let first = f.update(Some(68.0), 2.0);
        // 70 + 5 * 3 + 0.3 * 3 * 2
        assert_eq!(first, 87);
        // Sustained overshoot integrates up to the ceiling.
        for _ in 0..50 {
            f.update(Some(68.0), 2.0);
        }
        assert_eq!(f.pwm(), 100);
        // Back at target the integral holds the duty that got it there.
        let at_target = f.update(Some(65.0), 2.0);
        assert_eq!(at_target, 100);
        // Cooling below target walks it down smoothly.
        let cooler = f.update(Some(62.0), 2.0);
        assert!(cooler < 100 && cooler > 50, "{cooler}");
    }

    #[test]
    fn fan_goes_full_speed_far_above_target() {
        let mut f = FanController::new(FanCurve::new(65.0, 50), 50);
        assert_eq!(f.update(Some(75.0), 2.0), 100);
        // And does not crash to the floor on the next normal reading.
        assert!(f.update(Some(66.0), 2.0) >= 95);
    }
}
