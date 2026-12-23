// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! S9 fan controller (`fan-control` UIO window).
//!
//! Register map from the Braiins fan controller in `zynq-io-am1-s9`:
//! four read-only tachometer registers (`FAN[0..3]_RPS`, revolutions per
//! second) at offsets 0x00..0x0c, and the PWM duty cycle in percent at
//! 0x10 (only the low 8 bits are used).

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use super::uio::{self, FAN_CONTROL_UIO_NAME, Mmio, UioDeviceInfo};

/// Offset of the first tachometer register.
pub const FAN_RPS_BASE: usize = 0x00;
/// Number of tachometer registers.
pub const FAN_RPS_COUNT: usize = 4;
/// Offset of the PWM duty cycle register.
pub const FAN_PWM: usize = 0x10;

/// Duty cycle applied when the controller is dropped, so the hashboards
/// keep airflow whatever happens next.
pub const FAIL_SAFE_PWM: u8 = 100;

/// Validates a duty cycle (0-100 %).
pub fn pwm_register_value(percent: u8) -> Result<u32> {
    if percent > 100 {
        bail!("fan duty cycle {percent}% is above 100%");
    }
    Ok(u32::from(percent))
}

/// Converts a tachometer register (revolutions per second) to RPM.
pub fn rps_to_rpm(rps: u32) -> u32 {
    rps.saturating_mul(60)
}

/// Fan controller that falls back to [`FAIL_SAFE_PWM`] when dropped.
pub struct FanControl {
    regs: Mmio,
    current_pwm: u8,
}

impl FanControl {
    /// Maps the controller.
    pub fn open(devices: &[UioDeviceInfo]) -> Result<Self> {
        let info = uio::find(devices, FAN_CONTROL_UIO_NAME)
            .with_context(|| format!("UIO device {FAN_CONTROL_UIO_NAME} not found"))?;
        let regs = Mmio::open(info)?;
        let current_pwm = (regs.read(FAN_PWM) & 0xff) as u8;
        Ok(Self { regs, current_pwm })
    }

    /// Sets the duty cycle in percent.
    pub fn set_pwm(&mut self, percent: u8) -> Result<()> {
        self.regs.write(FAN_PWM, pwm_register_value(percent)?);
        self.current_pwm = percent;
        Ok(())
    }

    /// Duty cycle last written.
    pub fn pwm(&self) -> u8 {
        self.current_pwm
    }

    /// Reads all tachometers in RPM.
    pub fn rpm(&self) -> [u32; FAN_RPS_COUNT] {
        std::array::from_fn(|i| rps_to_rpm(self.regs.read(FAN_RPS_BASE + 4 * i)))
    }

    /// Number of fans with a non-zero tachometer reading.
    pub fn spinning(&self) -> usize {
        self.rpm().iter().filter(|&&r| r > 0).count()
    }
}

impl Drop for FanControl {
    fn drop(&mut self) {
        match self.set_pwm(FAIL_SAFE_PWM) {
            Ok(()) => info!(pwm = FAIL_SAFE_PWM, "Fans left at fail-safe speed."),
            Err(e) => warn!(error = %e, "Failed to set fail-safe fan speed."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pwm_values() {
        assert_eq!(pwm_register_value(0).unwrap(), 0);
        assert_eq!(pwm_register_value(70).unwrap(), 70);
        assert_eq!(pwm_register_value(100).unwrap(), 100);
        assert!(pwm_register_value(101).is_err());
    }

    #[test]
    fn rpm_conversion() {
        assert_eq!(rps_to_rpm(0), 0);
        assert_eq!(rps_to_rpm(100), 6000);
        assert_eq!(rps_to_rpm(u32::MAX), u32::MAX);
    }

    #[test]
    fn register_layout() {
        assert_eq!(FAN_PWM, FAN_RPS_BASE + 4 * FAN_RPS_COUNT);
    }
}
