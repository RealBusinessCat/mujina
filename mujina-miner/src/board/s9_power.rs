// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! Calibrated Antminer S9 wall-power model.
//!
//! The S9 has no PSU current sensor, so both the status feed and the
//! autotuner estimate wall power from chain voltage, chip clocks and fan
//! duty. Both use this one model so their numbers never diverge.
//!
//! Calibrated against a wall meter on a three-chain S9i across 7.95-8.30 V,
//! 375-525 MHz and 50-100 % fan duty: DC power is chip dynamic power
//! (`k * V^2 * f` per chip), chip leakage (`k * V^2` per chip), the fans
//! (cube of duty, the fan affinity law) and the control board, divided by
//! the PSU efficiency. The wall meter read a steady ~0.7 % above that, which
//! [`WALL_CALIBRATION`] folds in.

/// Dynamic DC watts per chip per MHz per volt squared.
pub const DYNAMIC_W_PER_CHIP_MHZ_V2: f64 = 0.000_102_8;
/// Leakage DC watts per chip per volt squared.
pub const LEAKAGE_W_PER_CHIP_V2: f64 = 0.003_8;
/// Control board DC watts.
pub const CONTROLLER_DC_W: f64 = 12.0;
/// DC watts of one spinning fan at minimal duty.
pub const FAN_IDLE_DC_W: f64 = 0.5;
/// Extra DC watts of one fan at 100 % duty.
pub const FAN_MAX_DYNAMIC_DC_W: f64 = 7.6;
/// PSU efficiency (DC out over AC in).
pub const PSU_EFFICIENCY: f64 = 0.90;
/// Measured wall power over the modeled value.
pub const WALL_CALIBRATION: f64 = 1.007;
/// Fans on a stock S9.
pub const FAN_COUNT: usize = 2;

/// DC watts of one hashboard chain.
pub fn chain_dc_watts(voltage_v: f64, chip_count: f64, sum_chip_freq_mhz: f64) -> f64 {
    let v2 = voltage_v * voltage_v;
    DYNAMIC_W_PER_CHIP_MHZ_V2 * sum_chip_freq_mhz * v2 + LEAKAGE_W_PER_CHIP_V2 * chip_count * v2
}

/// DC watts of one spinning fan at `duty_percent`.
pub fn fan_dc_watts(duty_percent: u8) -> f64 {
    let duty = f64::from(duty_percent.min(100)) / 100.0;
    FAN_IDLE_DC_W + FAN_MAX_DYNAMIC_DC_W * duty.powi(3)
}

/// DC watts shared by the whole rig: control board plus every fan.
pub fn shared_dc_watts(fan_duty_percent: u8) -> f64 {
    CONTROLLER_DC_W + FAN_COUNT as f64 * fan_dc_watts(fan_duty_percent)
}

/// Wall watts drawn for `dc_watts` of DC load.
pub fn wall_watts(dc_watts: f64) -> f64 {
    dc_watts / PSU_EFFICIENCY * WALL_CALIBRATION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_measured_wall_power() {
        // Locked profile measured at ~717 W on the wall meter: chains at
        // 7.95/8.00/7.95 V, chip clocks summing to 31500/26775/29877 MHz,
        // fans at 80 %.
        let chains = chain_dc_watts(7.95, 63.0, 31_500.0)
            + chain_dc_watts(8.0, 63.0, 26_775.0)
            + chain_dc_watts(7.95, 63.0, 29_877.0);
        let wall = wall_watts(chains + shared_dc_watts(80));
        assert!((wall - 717.4).abs() < 3.0, "modeled {wall:.1} W");
    }

    #[test]
    fn fan_power_follows_the_cube_of_duty() {
        assert!((fan_dc_watts(100) - 8.1).abs() < 1e-9);
        assert!((fan_dc_watts(50) - (0.5 + 7.6 / 8.0)).abs() < 1e-9);
        assert!(fan_dc_watts(150) == fan_dc_watts(100));
    }
}
