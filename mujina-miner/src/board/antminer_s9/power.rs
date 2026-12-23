// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! DC-DC power guard for an S9 hashboard.
//!
//! [`PowerGuard`] owns a hashboard PIC while its DC-DC converter may be on.
//! It sends heartbeats from a dedicated thread and turns the converter
//! off when it is shut down or dropped, including on early returns,
//! errors and unwinding panics. If the process dies without running
//! destructors, the PIC firmware itself cuts power about ten seconds
//! after the last heartbeat.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use parking_lot::Mutex;
use tracing::{debug, error, info, warn};

use super::i2c::I2cBus;
use super::pic::{self, HEARTBEAT_PERIOD, Pic, PicBus, Voltage};

/// [`PicBus`] over a shared Linux I2C bus.
pub struct PicI2c {
    bus: Arc<Mutex<I2cBus>>,
    address: u8,
}

impl PicI2c {
    pub fn new(bus: Arc<Mutex<I2cBus>>, chain: u8) -> Result<Self> {
        Ok(Self {
            bus,
            address: pic::i2c_address(chain)?,
        })
    }
}

impl PicBus for PicI2c {
    fn write_byte(&mut self, byte: u8) -> std::io::Result<()> {
        self.bus.lock().write_byte(self.address, byte)
    }

    fn read_byte(&mut self) -> std::io::Result<u8> {
        self.bus.lock().read_byte(self.address)
    }
}

/// Attempts at turning the converter off before giving up.
const DISABLE_ATTEMPTS: usize = 3;

/// Keeps a hashboard's DC-DC converter supervised while it is on.
pub struct PowerGuard<B: PicBus + 'static> {
    pic: Arc<Mutex<Pic<B>>>,
    chain: u8,
    stop: Arc<AtomicBool>,
    heartbeat: Option<JoinHandle<()>>,
    /// True while the converter may be on.
    live: bool,
}

impl<B: PicBus + 'static> PowerGuard<B> {
    /// Programs `voltage`, enables the converter and starts heartbeats.
    ///
    /// The guard counts as live before the first command is sent, so a
    /// failure part way through still ends with a disable command.
    pub fn enable(pic: Pic<B>, voltage: Voltage) -> Result<Self> {
        let chain = pic.chain();
        let mut guard = Self {
            pic: Arc::new(Mutex::new(pic)),
            chain,
            stop: Arc::new(AtomicBool::new(false)),
            heartbeat: None,
            live: true,
        };
        guard.pic.lock().set_voltage(voltage)?;
        info!(
            chain,
            volts = %format!("{:.2}", voltage.volts()),
            pic_value = voltage.to_pic()?,
            "PIC voltage set."
        );
        guard.pic.lock().enable_voltage(true)?;
        guard.start_heartbeat()?;
        info!(chain, "DC-DC converter enabled, heartbeat running.");
        Ok(guard)
    }

    fn start_heartbeat(&mut self) -> Result<()> {
        let pic = Arc::clone(&self.pic);
        let stop = Arc::clone(&self.stop);
        let chain = self.chain;
        let handle = thread::Builder::new()
            .name(format!("s9-pic{chain}-heartbeat"))
            .spawn(move || heartbeat_loop(pic, stop, chain))?;
        self.heartbeat = Some(handle);
        Ok(())
    }

    /// Switch the converter on or off while keeping the heartbeat running.
    ///
    /// Used to power-cycle the chips during chain reset.
    pub fn set_output(&mut self, on: bool) -> Result<()> {
        if on {
            self.live = true;
        }
        self.pic.lock().enable_voltage(on)?;
        debug!(chain = self.chain, on, "DC-DC output switched.");
        Ok(())
    }

    /// Change the programmed voltage.
    pub fn set_voltage(&mut self, voltage: Voltage) -> Result<()> {
        self.pic.lock().set_voltage(voltage)
    }

    /// Turn the converter off and stop the heartbeat.
    pub fn shutdown(&mut self) -> Result<()> {
        let result = if self.live {
            self.disable_with_retries()
        } else {
            Ok(())
        };
        self.stop_heartbeat();
        result
    }

    fn disable_with_retries(&mut self) -> Result<()> {
        let mut last = None;
        for _ in 0..DISABLE_ATTEMPTS {
            match self.pic.lock().enable_voltage(false) {
                Ok(()) => {
                    self.live = false;
                    info!(chain = self.chain, "DC-DC converter disabled.");
                    return Ok(());
                }
                Err(e) => last = Some(e),
            }
        }
        let e = last.expect("at least one attempt");
        error!(
            chain = self.chain,
            error = %e,
            "Failed to disable DC-DC converter; the PIC will cut power \
             about 10 s after the last heartbeat."
        );
        bail!(
            "chain {}: failed to disable DC-DC converter: {e}",
            self.chain
        )
    }

    fn stop_heartbeat(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.heartbeat.take() {
            let _ = handle.join();
        }
    }
}

impl<B: PicBus + 'static> Drop for PowerGuard<B> {
    fn drop(&mut self) {
        // Errors are already logged by shutdown().
        let _ = self.shutdown();
    }
}

fn heartbeat_loop<B: PicBus>(pic: Arc<Mutex<Pic<B>>>, stop: Arc<AtomicBool>, chain: u8) {
    let mut failures: u32 = 0;
    let mut next = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        if Instant::now() >= next {
            next += HEARTBEAT_PERIOD;
            match pic.lock().heartbeat() {
                Ok(()) => {
                    if failures > 0 {
                        info!(chain, failures, "PIC heartbeat recovered.");
                    }
                    failures = 0;
                }
                Err(e) => {
                    failures += 1;
                    if failures == 1 || failures.is_multiple_of(5) {
                        warn!(chain, failures, error = %e, "PIC heartbeat failed.");
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::antminer_s9::pic::tests::MockBus;
    use std::sync::Arc;

    /// Mock bus whose byte log is shared, so it can be inspected after the
    /// guard (which owns the bus) is dropped.
    struct SharedBus {
        inner: Arc<Mutex<MockBus>>,
    }

    impl PicBus for SharedBus {
        fn write_byte(&mut self, byte: u8) -> std::io::Result<()> {
            self.inner.lock().write_byte(byte)
        }
        fn read_byte(&mut self) -> std::io::Result<u8> {
            self.inner.lock().read_byte()
        }
    }

    const DISABLE: [u8; 4] = [0x55, 0xaa, 0x15, 0x00];
    const ENABLE: [u8; 4] = [0x55, 0xaa, 0x15, 0x01];

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn drop_disables_converter() {
        let log = Arc::new(Mutex::new(MockBus::default()));
        let pic = Pic::new(
            SharedBus {
                inner: Arc::clone(&log),
            },
            7,
        );
        let guard = PowerGuard::enable(pic, Voltage::new(8.6).unwrap()).unwrap();
        // Let at least one heartbeat go out.
        thread::sleep(Duration::from_millis(50));
        drop(guard);
        let written = log.lock().written.clone();
        assert_eq!(&written[..4], &[0x55, 0xaa, 0x10, 143]);
        assert!(contains(&written, &ENABLE));
        assert!(contains(&written, &[0x55, 0xaa, 0x16]));
        assert!(written.ends_with(&DISABLE));
    }

    /// Bus that NAKs a window of write attempts.
    struct FlakyBus {
        log: Arc<Mutex<Vec<u8>>>,
        attempts: usize,
        fail_from: usize,
        fail_count: usize,
    }

    impl PicBus for FlakyBus {
        fn write_byte(&mut self, byte: u8) -> std::io::Result<()> {
            let n = self.attempts;
            self.attempts += 1;
            if n >= self.fail_from && n < self.fail_from + self.fail_count {
                return Err(std::io::Error::other("nak"));
            }
            self.log.lock().push(byte);
            Ok(())
        }
        fn read_byte(&mut self) -> std::io::Result<u8> {
            Err(std::io::Error::other("no data"))
        }
    }

    #[test]
    fn failed_enable_still_disables() {
        let log = Arc::new(Mutex::new(Vec::new()));
        // The 4-byte set-voltage frame succeeds, then every retry of the
        // enable frame's first byte fails, so enable() returns an error.
        let pic = Pic::new(
            FlakyBus {
                log: Arc::clone(&log),
                attempts: 0,
                fail_from: 4,
                fail_count: 15,
            },
            7,
        )
        .with_retry_delay(Duration::ZERO);
        assert!(PowerGuard::enable(pic, Voltage::new(8.6).unwrap()).is_err());
        let written = log.lock().clone();
        assert!(!contains(&written, &ENABLE));
        assert!(written.ends_with(&DISABLE));
    }

    #[test]
    fn shutdown_is_idempotent() {
        let log = Arc::new(Mutex::new(MockBus::default()));
        let pic = Pic::new(
            SharedBus {
                inner: Arc::clone(&log),
            },
            7,
        );
        let mut guard = PowerGuard::enable(pic, Voltage::new(8.6).unwrap()).unwrap();
        guard.shutdown().unwrap();
        let n = log.lock().written.len();
        drop(guard);
        assert_eq!(log.lock().written.len(), n);
        assert!(log.lock().written.ends_with(&DISABLE));
    }

    #[test]
    fn power_cycle_keeps_guard_live() {
        let log = Arc::new(Mutex::new(MockBus::default()));
        let pic = Pic::new(
            SharedBus {
                inner: Arc::clone(&log),
            },
            7,
        );
        let mut guard = PowerGuard::enable(pic, Voltage::new(8.6).unwrap()).unwrap();
        guard.set_output(false).unwrap();
        guard.set_output(true).unwrap();
        drop(guard);
        assert!(log.lock().written.ends_with(&DISABLE));
    }
}
