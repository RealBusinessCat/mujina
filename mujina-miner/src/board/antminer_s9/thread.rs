// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! The Mujina [`HashThread`] for one Antminer S9 hashboard.
//!
//! Each powered chain gets a dedicated OS thread (the *hash loop*) that
//! owns the hardware outright: the s9io core, the PIC power guard and the
//! temperature sensor. The loop polls every millisecond and:
//!
//! 1. applies commands from the scheduler (new task, replace, idle),
//! 2. tops up the FPGA work FIFO from the current task while the FIFO is
//!    below its threshold (the FPGA paces frames out at `WORK_TIME`),
//! 3. drains the nonce FIFO, verifying every nonce in software before a
//!    [`Share`] goes to the scheduler,
//! 4. reads the temperature sensor every couple of seconds and runs the
//!    [`ThermalGuard`]; a trip stops work, powers the board off and
//!    latches the fans at 100 %,
//! 5. publishes status (hashrate from verified nonces, errors, temps),
//! 6. ramps the clock after every bring-up (see [`RAMP_START_MHZ`]).
//!
//! Polling MMIO from a plain thread keeps the hot path away from the
//! async runtime. The [`S9HashThread`] handle only forwards commands. When
//! the loop exits for any reason (shutdown, fault, handle dropped) it
//! powers the chain off and closes the event channel, which tells the
//! scheduler the thread is gone.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bitcoin::pow::Target;
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

use super::pic::Voltage;
use super::sensor::Temperature;
use super::thermal::{ThermalGuard, ThermalLimits, ThermalVerdict};
use super::work::{NonceCheck, WorkGenerator, WorkRegistry, check_nonce_with_lookup};
use crate::asic::bm1387::work::{MidstateCount, WorkSolution};
use crate::asic::bm1387::{self, CoreAddress, EXPECTED_CHIPS_ON_CHAIN, NUM_CORES_ON_CHIP};
use crate::asic::hash_thread::{
    HashTask, HashThread, HashThreadCapabilities, HashThreadEvent, HashThreadStatus,
};
use crate::job_source::MerkleRootKind;
use crate::types::{Difficulty, HashRate};

/// Hash loop poll period.
const POLL_INTERVAL: Duration = Duration::from_millis(1);
/// Work frames pushed per poll at most (matches the 32-frame FIFO cushion
/// so startup and post-block-flush refills finish in one poll).
const MAX_WORK_PER_POLL: usize = 32;
/// Nonce frames drained per poll at most.
const MAX_NONCES_PER_POLL: usize = 256;
/// Window of the hashrate estimate.
const HASHRATE_WINDOW: Duration = Duration::from_secs(60);
/// Shortest measured span before the chain's own hashrate is reported in
/// the telemetry as `measured_hashrate`.
const MEASURED_HASHRATE_MIN_SPAN: Duration = Duration::from_secs(30);
/// How often the hashrate in the telemetry and thread status is refreshed
/// between status log lines.
const HASHRATE_UPDATE: Duration = Duration::from_secs(2);

/// Every board start (program start and every restart) begins work at
/// this clock, or at the clock it is brought up for when that is lower,
/// then steps up by [`RAMP_STEP_MHZ`], holding each step for
/// [`RAMP_HOLD`] of hashing: 300 to 450 MHz takes about 30 s. This is a
/// precaution, not a proven cure: starting work at full clock is one large
/// load step. On the test miner a board that started slow was fine after
/// a restart that began at 300 MHz, but another slow start (after a
/// service restart, not a cold start) was also fixed by an ordinary
/// restart at 450 MHz.
pub const RAMP_START_MHZ: u32 = 300;
/// Clock step of the start ramp.
pub const RAMP_STEP_MHZ: u32 = 50;
/// Hashing time held at each clock of the start ramp before the next step
/// (the board passes it in [`ChainParams::ramp_hold`]).
pub const RAMP_HOLD: Duration = Duration::from_secs(10);

/// Broadcast clock a board is brought up at when it should run at
/// `target_hz`: the start of the ramp, or the target when that is lower.
pub fn ramp_start_hz(target_hz: u32) -> u32 {
    target_hz.min(RAMP_START_MHZ * 1_000_000)
}

/// A start ramp in progress.
#[derive(Debug, Clone, Copy)]
struct ClockRamp {
    /// Clock asked for now and the clock to reach, in Hz (before PLL rounding).
    now_hz: u32,
    target_hz: u32,
    /// When the next step is due; None while the board has no work, so
    /// only hashing time counts toward a hold.
    step_at: Option<Instant>,
    /// Apply the per-chip overrides at the end (the target is the
    /// configured clock).
    overrides: bool,
}

/// Whether `new` is the same mining job as `current`: same template,
/// extranonce allocation and ntime. The share target and share channel
/// may differ.
fn same_job(current: &HashTask, new: &HashTask) -> bool {
    fn same_merkle(a: &MerkleRootKind, b: &MerkleRootKind) -> bool {
        match (a, b) {
            (MerkleRootKind::Fixed(x), MerkleRootKind::Fixed(y)) => x == y,
            (MerkleRootKind::Computed(x), MerkleRootKind::Computed(y)) => {
                x.coinbase_prefix == y.coinbase_prefix
                    && x.extranonce_prefix == y.extranonce_prefix
                    && x.coinbase_suffix == y.coinbase_suffix
                    && x.merkle_branches == y.merkle_branches
            }
            _ => false,
        }
    }
    let (a, b) = (&current.template, &new.template);
    a.id == b.id
        && a.prev_blockhash == b.prev_blockhash
        && a.version.base() == b.version.base()
        && a.version.gp_bits_mask() == b.version.gp_bits_mask()
        && a.bits == b.bits
        && a.time == b.time
        && same_merkle(&a.merkle_root, &b.merkle_root)
        && current.ntime == new.ntime
        && current.extranonce == new.extranonce
        && current.extranonce_range == new.extranonce_range
}

/// Hardware a hash loop drives. Implemented by the board for a real
/// chain, and by a simulator in tests.
pub trait ChainHardware: Send + 'static {
    /// The work FIFO is below its threshold and wants another frame.
    fn wants_work(&mut self) -> bool;
    /// Queue one work frame (FIFO words).
    fn push_work(&mut self, words: &[u32]) -> Result<()>;
    /// Next nonce frame, if any.
    fn pop_nonce(&mut self) -> Result<Option<(u32, u32)>>;
    /// Drop queued work and unread nonces.
    fn flush_work(&mut self);
    /// Reads the hashboard temperature sensor.
    fn read_temperature(&mut self) -> Result<Temperature>;
    /// Responses the FPGA dropped for bad CRC (since bring-up).
    fn crc_errors(&mut self) -> u32;
    /// Updates the chain's PIC DC-DC voltage while running.
    fn set_voltage(&mut self, voltage: Voltage) -> Result<()> {
        let _ = voltage;
        Ok(())
    }
    /// Broadcast a new base PLL frequency (Hz) to all chips on the chain and
    /// return the actual locked PLL frequency in Hz.
    fn set_chain_freq(&mut self, pll_hz: u32) -> Result<u32> {
        Ok(pll_hz)
    }
    /// Sets a single chip's PLL frequency (Hz) via unicast write and updates
    /// FPGA work pacing for `max_chain_pll_hz`. Returns actual chip Hz.
    fn set_chip_freq(&mut self, chip: u8, pll_hz: u32, max_chain_pll_hz: u32) -> Result<u32> {
        let _ = (chip, max_chain_pll_hz);
        Ok(pll_hz)
    }
    /// Broadcast a new ticket mask (chip share difficulty) to every chip.
    fn set_ticket_mask(&mut self, mask: u32) -> Result<()> {
        let _ = mask;
        Ok(())
    }
    /// Turns the supply off for `off`, then power-cycles, resets and fully
    /// re-initialises the chain at its configured voltage with the broadcast
    /// clock `pll_hz` (never above the configured one), while it stays
    /// owned by this hash loop. The default is for hardware that cannot.
    fn restart(&mut self, abort: &AtomicBool, off: Duration, pll_hz: u32) -> Result<Restarted> {
        let _ = (abort, off, pll_hz);
        Err(anyhow!("this chain cannot be restarted on its own"))
    }
    /// Stops work, turns the DC-DC converter off and holds the chips in
    /// reset. Must be idempotent.
    fn power_off(&mut self);
}

/// Fixed parameters of one hash loop.
#[derive(Debug, Clone)]
pub struct ChainParams {
    /// Connector number (6, 7, 8).
    pub chain: u8,
    pub chips: usize,
    /// Broadcast clock running now, in Hz.
    pub pll_hz: u32,
    /// Configured broadcast clock (the end of every start ramp), in Hz.
    pub configured_pll_hz: u32,
    /// Configured per-chip clocks `(chip, Hz)`, applied once the board is
    /// at its configured clock.
    pub chip_overrides: Vec<(u8, u32)>,
    pub midstates: MidstateCount,
    /// Power-of-two difficulty programmed into the chips' ticket mask.
    pub chip_difficulty: u32,
    /// First work ID for real work (lower IDs went to opencore work).
    pub first_work_id: u32,
    pub thermal: ThermalLimits,
    pub temp_interval: Duration,
    pub status_interval: Duration,
    /// Hashing time at each step of the start ramp ([`RAMP_HOLD`]).
    pub ramp_hold: Duration,
}

impl ChainParams {
    /// Nominal hashrate: every core tries one nonce per clock.
    pub fn nominal_hashrate(&self) -> HashRate {
        HashRate::from(u64::from(self.pll_hz) * (self.chips * NUM_CORES_ON_CHIP) as u64)
    }
}

/// Per-chip nonce counters kept in a fixed-size array on the hot path.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChipStats {
    pub valid_nonces: u64,
    pub duplicates: u64,
    pub hw_errors: u64,
    pub below_target: u64,
}

/// Live state of a chain, shared with the board for telemetry and fan
/// control.
#[derive(Debug, Clone)]
pub struct ChainTelemetry {
    pub chain: u8,
    pub running: bool,
    pub hashing: bool,
    pub temperature: Option<Temperature>,
    pub hashrate: HashRate,
    /// This chain's hashrate from its own verified nonces, once at least
    /// [`MEASURED_HASHRATE_MIN_SPAN`] of hashing has been measured; None
    /// before that and while idle.
    pub measured_hashrate: Option<HashRate>,
    pub valid_nonces: u64,
    /// Running total of verified work (difficulty-1 units) since the hash
    /// thread started: each valid nonce adds the ticket difficulty in force
    /// when it was checked. Duplicates and hardware errors add nothing.
    pub valid_work: u64,
    pub hw_errors: u64,
    pub shares: u64,
    /// Set when the chain was shut down by a fault.
    pub fault: Option<String>,
    /// Chip ticket difficulty currently programmed (valid nonces each stand
    /// for `chip_difficulty * 2^32` hashes).
    pub chip_difficulty: u32,
    /// Per-chip counters for chips `0..63`, synced from the hash loop.
    pub chips: [ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    /// The broadcast clock in MHz while the start ramp runs (every chip
    /// runs it then); None once the board is at the clock it was brought
    /// up for.
    pub ramp_mhz: Option<u32>,
}

impl Default for ChainTelemetry {
    fn default() -> Self {
        Self {
            chain: 0,
            running: false,
            hashing: false,
            temperature: None,
            hashrate: HashRate::default(),
            measured_hashrate: None,
            valid_nonces: 0,
            valid_work: 0,
            hw_errors: 0,
            shares: 0,
            fault: None,
            chip_difficulty: 1,
            chips: [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN],
            ramp_mhz: None,
        }
    }
}

/// A chain after [`ChainHardware::restart`].
#[derive(Debug, Clone)]
pub struct Restarted {
    /// Broadcast PLL frequency the chain came back at, in Hz.
    pub pll_hz: u32,
    /// Ticket difficulty the chain came back at.
    pub chip_difficulty: u32,
    /// First temperature reading after the restart.
    pub reading: Temperature,
}

/// Called (from the hash loop) when a chain shuts itself down because of
/// a fault: the board forces the fans to full speed.
pub type FaultHook = Box<dyn Fn(u8, &str) + Send>;

/// Live tuning command sent from the board monitor's autotuner to a running
/// chain hash loop.
#[derive(Debug, Clone, Copy)]
pub enum TuneCommand {
    SetVoltage(Voltage),
    SetChainFreq {
        pll_hz: u32,
    },
    SetChipFreq {
        chip: u8,
        pll_hz: u32,
        max_chain_pll_hz: u32,
    },
    /// Reprogram the chips' ticket mask to this power-of-two difficulty.
    SetChipDifficulty(u32),
    /// Power-cycle and re-initialise this one hashboard (see
    /// [`ChainHardware::restart`]); the job resumes after.
    Restart {
        off: Duration,
        pll_hz: u32,
    },
}

/// Cloneable handle for dispatching live tuning commands to a chain hash loop.
#[derive(Clone)]
pub struct ChainTuneHandle {
    commands: std_mpsc::Sender<Command>,
}

impl ChainTuneHandle {
    /// Sends a live tuning command to the chain's hash loop.
    pub fn send(&self, cmd: TuneCommand) -> Result<()> {
        self.commands
            .send(Command::Tune(cmd))
            .map_err(|_| anyhow!("hash loop has stopped"))
    }
}

enum Command {
    Configure,
    Update(HashTask, oneshot::Sender<Result<Option<HashTask>>>),
    Replace(HashTask, oneshot::Sender<Result<Option<HashTask>>>),
    Idle(oneshot::Sender<Result<Option<HashTask>>>),
    Tune(TuneCommand),
}

/// Scheduler-facing handle of one S9 chain.
pub struct S9HashThread {
    name: String,
    commands: std_mpsc::Sender<Command>,
    event_rx: Option<mpsc::Receiver<HashThreadEvent>>,
    capabilities: HashThreadCapabilities,
    status: Arc<RwLock<HashThreadStatus>>,
}

impl S9HashThread {
    /// Starts the hash loop for a brought-up chain. Returns the handle and
    /// the loop's join handle (the board joins it on shutdown).
    pub fn spawn<H: ChainHardware>(
        params: ChainParams,
        hardware: H,
        telemetry: Arc<Mutex<ChainTelemetry>>,
        stop: Arc<AtomicBool>,
        on_fault: FaultHook,
    ) -> Result<(Self, JoinHandle<()>)> {
        let name = format!("Antminer S9 J{}", params.chain);
        let (commands, command_rx) = std_mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel(100);
        let status = Arc::new(RwLock::new(HashThreadStatus::default()));
        {
            let mut t = telemetry.lock();
            t.chain = params.chain;
            t.running = true;
            t.chip_difficulty = params.chip_difficulty;
        }
        // The board was brought up at the start of its ramp (see
        // `ramp_start_hz`); the loop steps it up to the configured clock.
        let start_hz = ramp_start_hz(params.configured_pll_hz);
        let ramp = (start_hz < params.configured_pll_hz).then_some(ClockRamp {
            now_hz: start_hz,
            target_hz: params.configured_pll_hz,
            step_at: None,
            overrides: true,
        });
        telemetry.lock().ramp_mhz = ramp.map(|r| r.now_hz / 1_000_000);
        let hash_loop = HashLoop {
            registry: WorkRegistry::new(params.midstates, params.first_work_id),
            chip_target: Difficulty::from(u64::from(params.chip_difficulty)).to_target(),
            guard: ThermalGuard::new(params.thermal),
            params,
            hw: hardware,
            commands: command_rx,
            events: event_tx,
            status: Arc::clone(&status),
            telemetry,
            stop,
            on_fault,
            generator: None,
            current: None,
            window: VecDeque::new(),
            rate_base: None,
            counters: Counters::default(),
            last_crc_errors: 0,
            ramp,
        };
        let join = thread::Builder::new()
            .name(format!("s9-j{}-hash", hash_loop.params.chain))
            .spawn(move || hash_loop.run())?;
        Ok((
            Self {
                name,
                commands,
                event_rx: Some(event_rx),
                capabilities: HashThreadCapabilities::default(),
                status,
            },
            join,
        ))
    }

    /// Returns a handle that can send live voltage/frequency updates to this chain.
    pub fn tune_handle(&self) -> ChainTuneHandle {
        ChainTuneHandle {
            commands: self.commands.clone(),
        }
    }

    async fn request(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<Option<HashTask>>>) -> Command,
    ) -> Result<Option<HashTask>> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(make(tx))
            .map_err(|_| anyhow!("{}: hash loop has stopped", self.name))?;
        rx.await
            .map_err(|_| anyhow!("{}: hash loop stopped before answering", self.name))?
    }
}

#[async_trait]
impl HashThread for S9HashThread {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &HashThreadCapabilities {
        &self.capabilities
    }

    async fn configure(&mut self) -> Result<()> {
        self.commands
            .send(Command::Configure)
            .map_err(|_| anyhow!("{}: hash loop has stopped", self.name))
    }

    async fn update_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        self.request(|tx| Command::Update(new_task, tx)).await
    }

    async fn replace_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        self.request(|tx| Command::Replace(new_task, tx)).await
    }

    async fn go_idle(&mut self) -> Result<Option<HashTask>> {
        self.request(Command::Idle).await
    }

    fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
        self.event_rx.take()
    }

    fn status(&self) -> HashThreadStatus {
        self.status.read().map(|s| s.clone()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy)]
struct Counters {
    valid: u64,
    /// Work of the valid nonces in difficulty-1 units (each adds the ticket
    /// difficulty it was found at), so the hashrate stays right across a
    /// ticket difficulty change.
    valid_work: u64,
    below_target: u64,
    hw_errors: u64,
    duplicates: u64,
    stale: u64,
    /// Nonces that failed under their reported work but verified under a
    /// recent earlier work: at a multiple of the chip work ID window
    /// (FPGA ID rebuilt too high), or at another distance.
    remapped_aliased: u64,
    remapped_other: u64,
    /// Hardware errors still carrying an opencore work ID.
    startup_nonces: u64,
    shares: u64,
    works: u64,
    chips: [ChipStats; EXPECTED_CHIPS_ON_CHAIN],
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            valid: 0,
            valid_work: 0,
            below_target: 0,
            hw_errors: 0,
            duplicates: 0,
            stale: 0,
            remapped_aliased: 0,
            remapped_other: 0,
            startup_nonces: 0,
            shares: 0,
            works: 0,
            chips: [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN],
        }
    }
}

/// Why the loop ended.
enum Exit {
    Stop,
    HandleDropped,
    Fault(String),
    /// A restart of this board failed: it stays off, the others go on.
    RestartFailed(String),
}

struct HashLoop<H: ChainHardware> {
    params: ChainParams,
    hw: H,
    commands: std_mpsc::Receiver<Command>,
    events: mpsc::Sender<HashThreadEvent>,
    status: Arc<RwLock<HashThreadStatus>>,
    telemetry: Arc<Mutex<ChainTelemetry>>,
    stop: Arc<AtomicBool>,
    on_fault: FaultHook,
    registry: WorkRegistry,
    chip_target: Target,
    guard: ThermalGuard,
    generator: Option<WorkGenerator>,
    current: Option<HashTask>,
    /// (time, valid difficulty-1 work so far) samples for the hashrate estimate.
    window: VecDeque<(Instant, u64)>,
    /// Start of the current hashing period: the oldest point the
    /// estimate may use once older samples have left the window.
    rate_base: Option<(Instant, u64)>,
    counters: Counters,
    last_crc_errors: u32,
    /// The start ramp, while it runs.
    ramp: Option<ClockRamp>,
}

impl<H: ChainHardware> HashLoop<H> {
    fn run(mut self) {
        let chain = self.params.chain;
        info!(
            chain,
            chips = self.params.chips,
            mhz = self.params.pll_hz / 1_000_000,
            midstates = self.params.midstates.count(),
            chip_difficulty = self.params.chip_difficulty,
            nominal = %self.params.nominal_hashrate().to_human_readable(),
            "Hash loop started; waiting for work."
        );
        let exit = self.main_loop();
        self.hw.power_off();
        self.set_active(false);
        {
            let mut t = self.telemetry.lock();
            t.running = false;
            t.hashing = false;
            t.ramp_mhz = None;
        }
        match exit {
            Exit::Stop => info!(chain, "Hash loop stopped; hashboard powered off."),
            Exit::HandleDropped => {
                info!(
                    chain,
                    "Scheduler released the chain; hashboard powered off."
                )
            }
            Exit::RestartFailed(reason) => {
                error!(
                    chain,
                    reason = %reason,
                    "Hashboard restart failed; this board stays off and the others keep hashing."
                );
                self.telemetry.lock().fault = Some(format!("restart failed: {reason}"));
            }
            Exit::Fault(reason) => {
                error!(
                    chain,
                    reason = %reason,
                    "CHAIN SHUT DOWN: work stopped, DC-DC converter off, fans forced to 100 %."
                );
                self.telemetry.lock().fault = Some(reason.clone());
                (self.on_fault)(chain, &reason);
            }
        }
        // Dropping self closes the event channel: the scheduler drops us.
    }

    fn main_loop(&mut self) -> Exit {
        let start = Instant::now();
        // Read the sensor right away: never hash before one good reading.
        let mut next_temp = start;
        let mut next_status = start + self.params.status_interval;
        let mut next_rate = start + HASHRATE_UPDATE;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Exit::Stop;
            }
            loop {
                match self.commands.try_recv() {
                    Ok(Command::Tune(TuneCommand::Restart { off, pll_hz })) => {
                        if let Err(e) = self.restart_chain(off, pll_hz) {
                            // A stop request during the supply-off time or
                            // the bring-up ends the restart: stop as usual,
                            // with the supply left off.
                            if self.stop.load(Ordering::SeqCst) {
                                return Exit::Stop;
                            }
                            return Exit::RestartFailed(format!("{e:#}"));
                        }
                    }
                    Ok(cmd) => self.handle_command(cmd),
                    Err(std_mpsc::TryRecvError::Empty) => break,
                    Err(std_mpsc::TryRecvError::Disconnected) => return Exit::HandleDropped,
                }
            }
            let now = Instant::now();
            if now >= next_temp {
                next_temp = now + self.params.temp_interval;
                if let Some(reason) = self.check_temperature() {
                    return Exit::Fault(reason);
                }
            }
            if let Err(e) = self.feed_work() {
                return Exit::Fault(format!("work FIFO stopped accepting work: {e:#}"));
            }
            self.step_ramp(now);
            self.drain_nonces();
            if now >= next_status {
                next_status = now + self.params.status_interval;
                next_rate = now + HASHRATE_UPDATE;
                self.report_status(now);
            } else if now >= next_rate {
                next_rate = now + HASHRATE_UPDATE;
                self.publish_hashrate(now);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn handle_command(&mut self, cmd: Command) {
        match cmd {
            Command::Configure => {
                let rate = self.params.nominal_hashrate();
                if self
                    .events
                    .try_send(HashThreadEvent::ExpectedHashRate(rate))
                    .is_err()
                {
                    debug!(
                        chain = self.params.chain,
                        "Event channel closed during configure."
                    );
                }
            }
            Command::Update(task, reply) => {
                let result = self.start_task(task, false);
                let _ = reply.send(result);
            }
            Command::Replace(task, reply) => {
                let result = self.start_task(task, true);
                let _ = reply.send(result);
            }
            Command::Idle(reply) => {
                self.generator = None;
                self.hw.flush_work();
                self.set_active(false);
                debug!(chain = self.params.chain, "Going idle.");
                let _ = reply.send(Ok(self.current.take()));
            }
            Command::Tune(tune) => self.handle_tune(tune),
        }
    }

    fn handle_tune(&mut self, tune: TuneCommand) {
        let chain = self.params.chain;
        // The autotuner waits for the ramp to end before it changes a
        // clock; if it does change one, it is in charge from here.
        if matches!(
            tune,
            TuneCommand::SetChainFreq { .. } | TuneCommand::SetChipFreq { .. }
        ) && self.ramp.is_some()
        {
            warn!(
                chain,
                "Start ramp ended early by a clock change from the autotuner."
            );
            self.end_ramp();
        }
        match tune {
            TuneCommand::SetVoltage(voltage) => {
                if let Err(e) = self.hw.set_voltage(voltage) {
                    warn!(
                        chain,
                        error = format!("{e:#}"),
                        "Live voltage update failed."
                    );
                } else {
                    info!(
                        chain,
                        voltage_v = %format!("{:.2}", voltage.volts()),
                        "Autotuner updated chain voltage."
                    );
                }
            }
            TuneCommand::SetChainFreq { pll_hz } => match self.hw.set_chain_freq(pll_hz) {
                Ok(actual_hz) => {
                    self.params.pll_hz = actual_hz;
                    info!(
                        chain,
                        mhz = %format!("{:.2}", f64::from(actual_hz) / 1e6),
                        "Autotuner updated chain base frequency."
                    );
                }
                Err(e) => {
                    warn!(
                        chain,
                        error = format!("{e:#}"),
                        "Live chain frequency update failed."
                    );
                }
            },
            TuneCommand::SetChipDifficulty(difficulty) => self.set_chip_difficulty(difficulty),
            // Handled in main_loop, which can end the loop if it fails.
            TuneCommand::Restart { .. } => {}
            TuneCommand::SetChipFreq {
                chip,
                pll_hz,
                max_chain_pll_hz,
            } => {
                if let Err(e) = self.hw.set_chip_freq(chip, pll_hz, max_chain_pll_hz) {
                    warn!(
                        chain,
                        chip,
                        error = format!("{e:#}"),
                        "Live per-chip frequency update failed."
                    );
                } else {
                    debug!(
                        chain,
                        chip,
                        mhz = pll_hz / 1_000_000,
                        "Autotuner updated chip frequency."
                    );
                }
            }
        }
    }

    /// Restarts this hashboard in place: work stops, the supply stays off
    /// for `off`, the chain is brought up again at its configured voltage
    /// at the start of a ramp to the clock `pll_hz` (never above the
    /// configured one), and the current job resumes. Fans and the other boards are not touched; the
    /// thermal guard keeps checking this board's sensor afterwards.
    fn restart_chain(&mut self, off: Duration, pll_hz: u32) -> Result<()> {
        let chain = self.params.chain;
        warn!(
            chain,
            "Restarting hashboard: power-cycle, reset and full bring-up at the configured settings."
        );
        let task = self.current.take();
        self.generator = None;
        self.registry.clear();
        self.set_active(false);
        self.telemetry.lock().hashing = false;
        self.end_ramp();
        let target_hz = pll_hz.min(self.params.configured_pll_hz);
        let start_hz = ramp_start_hz(target_hz);
        let restarted = self.hw.restart(&self.stop, off, start_hz)?;
        self.ramp = (start_hz < target_hz).then_some(ClockRamp {
            now_hz: start_hz,
            target_hz,
            step_at: None,
            overrides: target_hz == self.params.configured_pll_hz,
        });
        self.telemetry.lock().ramp_mhz = self.ramp.map(|r| r.now_hz / 1_000_000);
        self.params.pll_hz = restarted.pll_hz;
        self.params.chip_difficulty = restarted.chip_difficulty;
        self.chip_target = Difficulty::from(u64::from(restarted.chip_difficulty)).to_target();
        {
            let mut t = self.telemetry.lock();
            t.chip_difficulty = restarted.chip_difficulty;
            t.temperature = Some(restarted.reading);
        }
        info!(chain, "Hashboard restarted at its configured settings.");
        if let Some(task) = task {
            self.start_task(task, true)?;
        }
        Ok(())
    }

    /// Advances the start ramp: one clock step after each
    /// [`ChainParams::ramp_hold`] of hashing. Never blocks, so commands, the thermal guard and a stop
    /// are handled as usual meanwhile. The FPGA work pacing follows each
    /// step (`set_chain_freq`), and the per-chip overrides are applied
    /// only once the board is at its configured clock.
    fn step_ramp(&mut self, now: Instant) {
        let Some(mut ramp) = self.ramp else {
            return;
        };
        if self.generator.is_none() {
            // No work: the hold starts again when work comes.
            ramp.step_at = None;
            self.ramp = Some(ramp);
            return;
        }
        let Some(step_at) = ramp.step_at else {
            ramp.step_at = Some(now + self.params.ramp_hold);
            self.ramp = Some(ramp);
            return;
        };
        if now < step_at {
            return;
        }
        let chain = self.params.chain;
        let next_hz = (ramp.now_hz + RAMP_STEP_MHZ * 1_000_000).min(ramp.target_hz);
        match self.hw.set_chain_freq(next_hz) {
            Ok(actual_hz) => self.params.pll_hz = actual_hz,
            Err(e) => {
                // Left at the clock it has; the autotuner's checks judge it.
                error!(
                    chain,
                    error = format!("{e:#}"),
                    "Start ramp clock step failed; the board stays at {} MHz.",
                    ramp.now_hz / 1_000_000
                );
                self.end_ramp();
                return;
            }
        }
        ramp.now_hz = next_hz;
        ramp.step_at = Some(now + self.params.ramp_hold);
        self.ramp = Some(ramp);
        self.telemetry.lock().ramp_mhz = Some(next_hz / 1_000_000);
        if next_hz < ramp.target_hz {
            debug!(chain, mhz = next_hz / 1_000_000, "Start ramp step.");
            return;
        }
        if ramp.overrides {
            self.apply_chip_overrides();
        }
        info!(
            chain,
            mhz = ramp.target_hz / 1_000_000,
            "Start ramp done; the board is at its clock."
        );
        self.end_ramp();
        // Measure the hashrate from here, so the low ramp clocks do not
        // pull the first minute's figure under the expected speed.
        self.window.clear();
        self.rate_base = Some((now, self.counters.valid_work));
    }

    /// Ends the start ramp where it is.
    fn end_ramp(&mut self) {
        self.ramp = None;
        self.telemetry.lock().ramp_mhz = None;
    }

    /// Sets the configured per-chip clocks, pacing the FPGA work for the
    /// fastest chip.
    fn apply_chip_overrides(&mut self) {
        let chain = self.params.chain;
        let overrides: Vec<(u8, u32)> = self
            .params
            .chip_overrides
            .iter()
            .copied()
            .filter(|&(chip, _)| usize::from(chip) < self.params.chips)
            .collect();
        let max_hz = overrides
            .iter()
            .map(|&(_, hz)| hz)
            .fold(self.params.pll_hz, u32::max);
        for (chip, hz) in overrides {
            if let Err(e) = self.hw.set_chip_freq(chip, hz, max_hz) {
                warn!(
                    chain,
                    chip,
                    error = format!("{e:#}"),
                    "Per-chip clock override failed after the start ramp."
                );
            }
        }
    }

    /// Programs a new chip ticket difficulty and verifies nonces against it.
    ///
    /// Nonces already in flight at the old difficulty may be counted once
    /// as below target after a raise; the hashrate stays exact because each
    /// valid nonce carries the difficulty it was accepted at.
    fn set_chip_difficulty(&mut self, difficulty: u32) {
        let chain = self.params.chain;
        if difficulty == self.params.chip_difficulty {
            return;
        }
        let result = bm1387::ticket_mask(difficulty)
            .map_err(|e| anyhow!("{e}"))
            .and_then(|mask| self.hw.set_ticket_mask(mask));
        match result {
            Ok(()) => {
                self.params.chip_difficulty = difficulty;
                self.chip_target = Difficulty::from(u64::from(difficulty)).to_target();
                self.telemetry.lock().chip_difficulty = difficulty;
                info!(
                    chain,
                    chip_difficulty = difficulty,
                    "Chip ticket difficulty updated."
                );
            }
            Err(e) => warn!(
                chain,
                chip_difficulty = difficulty,
                error = format!("{e:#}"),
                "Chip ticket difficulty update failed."
            ),
        }
    }

    /// Switch to `task`. With `replace` the old work is invalid: queued
    /// frames are flushed and late nonces for it are ignored.
    fn start_task(&mut self, task: HashTask, replace: bool) -> Result<Option<HashTask>> {
        if self.guard_has_no_reading() {
            // check_temperature runs first in every poll, so this only
            // happens if the sensor failed its very first read.
            return Err(anyhow!(
                "chain {}: no temperature reading yet; refusing to hash",
                self.params.chain
            ));
        }
        // An update that carries the job already being hashed (the dummy
        // source re-sends its job every 30 s) must not restart the search
        // space: that would resend headers the chips already hashed.
        if !replace
            && self.generator.is_some()
            && self
                .current
                .as_ref()
                .is_some_and(|current| same_job(current, &task))
        {
            debug!(
                chain = self.params.chain,
                job = %task.template.id,
                "Job re-sent unchanged; continuing the current search space."
            );
            if let Some(generator) = self.generator.as_mut() {
                generator.set_task(Arc::new(task.clone()));
            }
            self.current = Some(task);
            return Ok(None);
        }
        let generator = WorkGenerator::new(Arc::new(task.clone()), self.params.midstates)?;
        if replace {
            self.hw.flush_work();
            self.registry.clear();
        }
        if self.current.is_none() {
            // First work of a hashing period: start the hashrate window
            // here so the first status report already spans real time.
            self.rate_base = Some((Instant::now(), self.counters.valid_work));
            self.window.clear();
            info!(
                chain = self.params.chain,
                job = %task.template.id,
                "Hashing started."
            );
        } else {
            debug!(chain = self.params.chain, job = %task.template.id, replace, "New work.");
        }
        self.generator = Some(generator);
        self.set_active(true);
        Ok(self.current.replace(task))
    }

    fn guard_has_no_reading(&self) -> bool {
        self.telemetry.lock().temperature.is_none()
    }

    fn feed_work(&mut self) -> Result<()> {
        let Some(generator) = self.generator.as_mut() else {
            return Ok(());
        };
        for _ in 0..MAX_WORK_PER_POLL {
            if !self.hw.wants_work() {
                break;
            }
            let (frame, item) = match generator.next_work(self.registry.next_id()) {
                Ok(w) => w,
                Err(e) => {
                    error!(chain = self.params.chain, error = %format!("{e:#}"), "Cannot build work; going idle.");
                    self.generator = None;
                    self.set_active(false);
                    return Ok(());
                }
            };
            let words = frame.to_fifo_words(self.params.midstates)?;
            self.hw.push_work(&words)?;
            self.registry.insert(item);
            self.counters.works += 1;
        }
        Ok(())
    }

    fn drain_nonces(&mut self) {
        for _ in 0..MAX_NONCES_PER_POLL {
            let (w1, w2) = match self.hw.pop_nonce() {
                Ok(Some(words)) => words,
                Ok(None) => break,
                Err(e) => {
                    warn!(chain = self.params.chain, error = %format!("{e:#}"), "Nonce FIFO read failed.");
                    self.counters.hw_errors += 1;
                    break;
                }
            };
            let solution = WorkSolution::from_fifo_words(self.params.midstates, w1, w2);
            self.handle_nonce(&solution);
        }
    }

    fn handle_nonce(&mut self, solution: &WorkSolution) {
        let chain = self.params.chain;
        let (check, found) = check_nonce_with_lookup(
            &mut self.registry,
            solution,
            self.chip_target,
            self.params.midstates,
        );
        if let Some(found) = found {
            if found.aliased {
                self.counters.remapped_aliased += 1;
            } else {
                self.counters.remapped_other += 1;
            }
            debug!(
                chain,
                nonce = %format!("{:#010x}", solution.nonce),
                reported_work_id = solution.work_id,
                found_work_id = found.work_id,
                age = found.age,
                midstate = solution.midstate_idx,
                aliased = found.aliased,
                "Nonce verified under an earlier work than the one it was reported for."
            );
        }
        // The work the nonce belongs to (differs from the reported ID
        // only when the lookup found it under an earlier work).
        let work_id = found.map_or(solution.work_id, |f| f.work_id);
        // BM1387 encodes the linear chip index (0..=62) in nonce bits 7..=2.
        let core = CoreAddress::from_nonce(solution.nonce);
        let chip_idx = usize::from(core.chip);
        match check {
            NonceCheck::Valid { share, hash_zeros } => {
                self.counters.valid += 1;
                self.counters.valid_work += u64::from(self.params.chip_difficulty);
                if let Some(chip) = self.counters.chips.get_mut(chip_idx) {
                    chip.valid_nonces += 1;
                }
                self.forward_share(work_id, solution.nonce, hash_zeros, share);
            }
            NonceCheck::BelowChipTarget { share, hash_zeros } => {
                // Sub-ticket-mask hashes (e.g. from a chip whose TICKET_MASK
                // reset after a brownout) must not increment `valid` or
                // inflate the ticket-difficulty hashrate estimate.
                self.counters.below_target += 1;
                if let Some(chip) = self.counters.chips.get_mut(chip_idx) {
                    chip.below_target += 1;
                }
                self.forward_share(work_id, solution.nonce, hash_zeros, share);
                debug!(
                    chain,
                    nonce = %format!("{:#010x}", solution.nonce),
                    zeros = hash_zeros,
                    chip = core.chip,
                    core = core.core,
                    "Nonce met diff-1 but fell below chip ticket target."
                );
            }
            NonceCheck::HardwareError => {
                self.counters.hw_errors += 1;
                if let Some(chip) = self.counters.chips.get_mut(chip_idx) {
                    chip.hw_errors += 1;
                }
                if solution.work_id < self.params.first_work_id {
                    // Still tagged with an opencore (startup) work ID.
                    self.counters.startup_nonces += 1;
                }
                debug!(
                    chain,
                    nonce = %format!("{:#010x}", solution.nonce),
                    work_id = solution.work_id,
                    midstate = solution.midstate_idx,
                    chip = core.chip,
                    core = core.core,
                    "Nonce failed software verification (hardware error)."
                );
            }
            NonceCheck::Duplicate => {
                // A nonce the chips already reported for this work. It was
                // verified the first time, so it is not a hardware error;
                // it is dropped so a share is never sent twice.
                self.counters.duplicates += 1;
                if let Some(chip) = self.counters.chips.get_mut(chip_idx) {
                    chip.duplicates += 1;
                }
                debug!(
                    chain,
                    nonce = %format!("{:#010x}", solution.nonce),
                    work_id,
                    midstate = solution.midstate_idx,
                    "Duplicate nonce dropped."
                );
            }
            NonceCheck::UnknownWork => self.counters.stale += 1,
        }
    }

    fn forward_share(
        &mut self,
        work_id: u32,
        nonce: u32,
        hash_zeros: u32,
        share: Option<crate::asic::hash_thread::Share>,
    ) {
        let Some(share) = share else { return };
        let chain = self.params.chain;
        let task = &self.registry.get_mut(work_id).expect("just checked").task;
        match task.share_tx.try_send(share) {
            Ok(()) => {
                self.counters.shares += 1;
                debug!(
                    chain,
                    nonce = %format!("{:#010x}", nonce),
                    zeros = hash_zeros,
                    "Verified share sent."
                );
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                debug!(chain, "Share channel full; share dropped.")
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                debug!(chain, "Share channel closed (task replaced).")
            }
        }
    }

    /// Reads the sensor and applies the guard. Returns the trip reason.
    fn check_temperature(&mut self) -> Option<String> {
        let chain = self.params.chain;
        let reading = match self.hw.read_temperature() {
            Ok(t) => Some(t),
            Err(e) => {
                warn!(chain, error = %format!("{e:#}"), "Temperature read failed.");
                None
            }
        };
        let verdict = self.guard.observe(reading.as_ref());
        match verdict {
            ThermalVerdict::Ok => {
                let t = reading.expect("ok verdict has a reading");
                debug!(chain, die_c = ?t.die_c(), pcb_c = ?t.pcb_c(), "Temperature.");
                let mut tel = self.telemetry.lock();
                tel.temperature = Some(t);
                drop(tel);
                if let Ok(mut s) = self.status.write() {
                    s.temperature_c = t.die_c().or(t.pcb_c());
                }
                None
            }
            ThermalVerdict::ReadFailed { failures } => {
                warn!(
                    chain,
                    failures,
                    limit = self.guard.limits().max_read_failures,
                    "No usable temperature reading."
                );
                None
            }
            ThermalVerdict::Trip(reason) => {
                // Stop feeding work first; power goes off on exit.
                self.generator = None;
                self.hw.flush_work();
                Some(reason.to_string())
            }
        }
    }

    /// Hashrate from verified nonces over the last [`HASHRATE_WINDOW`], and
    /// the time span it was measured over.
    fn update_hashrate(&mut self, now: Instant) -> (HashRate, Duration) {
        let valid = self.counters.valid_work;
        self.window.push_back((now, valid));
        // Drop samples older than the window, but keep one as the start
        // of the measured span.
        while self.window.len() > 1
            && self
                .window
                .get(1)
                .is_some_and(|(t, _)| now.duration_since(*t) > HASHRATE_WINDOW)
        {
            self.window.pop_front();
        }
        let oldest = match (self.window.front(), self.rate_base) {
            (Some(&front), Some(base)) if front.0 < base.0 => base,
            (Some(&front), _) => front,
            (None, Some(base)) => base,
            (None, None) => return (HashRate::default(), Duration::ZERO),
        };
        let (t0, v0) = oldest;
        if now <= t0 || valid < v0 {
            return (HashRate::default(), Duration::ZERO);
        }
        let span = now.duration_since(t0);
        // Each unit of difficulty-1 work stands for 2^32 hashes.
        let hashes = (valid - v0) as f64 * 4_294_967_296.0;
        (HashRate::from((hashes / span.as_secs_f64()) as u64), span)
    }

    /// The hashrate to publish as `measured_hashrate`: only while hashing
    /// and once the estimate spans long enough to be meaningful.
    fn measured(&self, hashrate: HashRate, span: Duration) -> Option<HashRate> {
        (self.generator.is_some() && span >= MEASURED_HASHRATE_MIN_SPAN).then_some(hashrate)
    }

    /// Refresh the hashrate everywhere it is read (board telemetry, thread
    /// status) without logging.
    fn publish_hashrate(&mut self, now: Instant) {
        let (hashrate, span) = self.update_hashrate(now);
        let measured = self.measured(hashrate, span);
        {
            let mut tel = self.telemetry.lock();
            tel.hashrate = hashrate;
            tel.measured_hashrate = measured;
            tel.valid_nonces = self.counters.valid;
            tel.valid_work = self.counters.valid_work;
            tel.hw_errors = self.counters.hw_errors;
            tel.shares = self.counters.shares;
            tel.chips = self.counters.chips;
        }
        if let Ok(mut s) = self.status.write() {
            s.hashrate = hashrate;
        }
    }

    fn report_status(&mut self, now: Instant) {
        let (hashrate, span) = self.update_hashrate(now);
        let measured = self.measured(hashrate, span);
        let c = self.counters;
        let crc = self.hw.crc_errors();
        if crc > self.last_crc_errors {
            warn!(
                chain = self.params.chain,
                new = crc - self.last_crc_errors,
                total = crc,
                "Chain responses dropped for bad CRC."
            );
            self.last_crc_errors = crc;
        }
        let temperature = {
            let mut tel = self.telemetry.lock();
            tel.hashrate = hashrate;
            tel.measured_hashrate = measured;
            tel.valid_nonces = c.valid;
            tel.valid_work = c.valid_work;
            tel.hw_errors = c.hw_errors;
            tel.shares = c.shares;
            tel.chips = c.chips;
            tel.hashing = self.generator.is_some();
            tel.temperature
        };
        let fmt_c = |v: Option<f32>| v.map_or_else(|| "n/a".to_string(), |c| format!("{c:.1}"));
        if self.generator.is_some() {
            info!(
                chain = self.params.chain,
                hashrate = %hashrate.to_human_readable(),
                nominal = %self.params.nominal_hashrate().to_human_readable(),
                valid_nonces = c.valid,
                below_target = c.below_target,
                hw_errors = c.hw_errors,
                remapped_aliased = c.remapped_aliased,
                remapped_other = c.remapped_other,
                startup_nonces = c.startup_nonces,
                shares = c.shares,
                stale = c.stale,
                duplicates = c.duplicates,
                works = c.works,
                die_c = %fmt_c(temperature.and_then(|t| t.die_c())),
                pcb_c = %fmt_c(temperature.and_then(|t| t.pcb_c())),
                "Chain status."
            );
        } else {
            info!(
                chain = self.params.chain,
                die_c = %fmt_c(temperature.and_then(|t| t.die_c())),
                pcb_c = %fmt_c(temperature.and_then(|t| t.pcb_c())),
                "Chain idle (powered, no work)."
            );
        }
        let status = HashThreadStatus {
            hashrate,
            chip_shares_found: c.valid,
            pool_shares_submitted: c.shares,
            hardware_errors: c.hw_errors,
            temperature_c: temperature.and_then(|t| t.die_c().or(t.pcb_c())),
            is_active: self.generator.is_some(),
        };
        if let Ok(mut s) = self.status.write() {
            *s = status.clone();
        }
        let _ = self.events.try_send(HashThreadEvent::StatusUpdate(status));
    }

    fn set_active(&self, active: bool) {
        if let Ok(mut s) = self.status.write() {
            s.is_active = active;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::antminer_s9::sensor::Measurement;
    use crate::board::antminer_s9::work::tests::{MASK2, block_task};
    use crate::job_source::test_blocks::block_881423;
    use std::sync::atomic::AtomicUsize;

    /// Clock writes a test board records: (None, Hz) for a broadcast,
    /// (Some(chip), Hz) for one chip. A named type keeps clippy happy.
    type ClockLog = Arc<Mutex<Vec<(Option<u8>, u32)>>>;

    #[derive(Clone, Default)]
    struct Sim {
        pushed: Arc<Mutex<Vec<Vec<u32>>>>,
        nonces: Arc<Mutex<VecDeque<(u32, u32)>>>,
        temps: Arc<Mutex<VecDeque<Option<Temperature>>>>,
        last_temp: Arc<Mutex<Option<Temperature>>>,
        flushes: Arc<AtomicUsize>,
        powered_off: Arc<AtomicBool>,
        /// Ticket masks written to the chips.
        masks: Arc<Mutex<Vec<u32>>>,
        /// Stop asking for work after this many frames.
        max_works: usize,
        /// (supply-off time, start clock) of each restart asked for.
        restarts: Arc<Mutex<Vec<(Duration, u32)>>>,
        /// Make restarts fail.
        fail_restart: bool,
        /// Clock writes in order: (None, Hz) broadcast, (Some(chip), Hz) one chip.
        clocks: ClockLog,
    }

    fn cool() -> Temperature {
        Temperature {
            local: Measurement::Ok(40.0),
            remote: Measurement::Ok(55.0),
            die_estimated: false,
        }
    }

    impl ChainHardware for Sim {
        fn wants_work(&mut self) -> bool {
            self.pushed.lock().len() < self.max_works
        }
        fn push_work(&mut self, words: &[u32]) -> Result<()> {
            self.pushed.lock().push(words.to_vec());
            Ok(())
        }
        fn pop_nonce(&mut self) -> Result<Option<(u32, u32)>> {
            Ok(self.nonces.lock().pop_front())
        }
        fn flush_work(&mut self) {
            self.flushes.fetch_add(1, Ordering::SeqCst);
        }
        fn read_temperature(&mut self) -> Result<Temperature> {
            let next = self.temps.lock().pop_front();
            let t = match next {
                Some(t) => t,
                None => *self.last_temp.lock(),
            };
            *self.last_temp.lock() = t;
            t.ok_or_else(|| anyhow!("sensor silent"))
        }
        fn crc_errors(&mut self) -> u32 {
            0
        }
        fn power_off(&mut self) {
            self.powered_off.store(true, Ordering::SeqCst);
        }
        fn restart(&mut self, abort: &AtomicBool, off: Duration, pll_hz: u32) -> Result<Restarted> {
            self.restarts.lock().push((off, pll_hz));
            // The supply-off wait, as the hardware does it.
            super::super::sleep_or_abort(off, abort)?;
            if self.fail_restart {
                return Err(anyhow!("chips did not answer"));
            }
            Ok(Restarted {
                pll_hz,
                chip_difficulty: 64,
                reading: cool(),
            })
        }
        fn set_ticket_mask(&mut self, mask: u32) -> Result<()> {
            self.masks.lock().push(mask);
            Ok(())
        }
        fn set_chain_freq(&mut self, pll_hz: u32) -> Result<u32> {
            self.clocks.lock().push((None, pll_hz));
            Ok(pll_hz)
        }
        fn set_chip_freq(&mut self, chip: u8, pll_hz: u32, max_chain_pll_hz: u32) -> Result<u32> {
            assert!(
                max_chain_pll_hz >= pll_hz,
                "work pacing below a chip's clock"
            );
            self.clocks.lock().push((Some(chip), pll_hz));
            Ok(pll_hz)
        }
    }

    fn params() -> ChainParams {
        ChainParams {
            chain: 7,
            chips: 63,
            pll_hz: 250_000_000,
            midstates: MidstateCount::FOUR,
            chip_difficulty: 64,
            first_work_id: 114,
            thermal: ThermalLimits::default(),
            temp_interval: Duration::from_millis(5),
            status_interval: Duration::from_millis(20),
            // 250 MHz is below the ramp start: no ramp.
            configured_pll_hz: 250_000_000,
            chip_overrides: Vec::new(),
            ramp_hold: Duration::from_millis(20),
        }
    }

    /// A 450 MHz board with chip 5 at 475 MHz, brought up at 300 MHz.
    fn ramp_params(hold: Duration) -> ChainParams {
        ChainParams {
            pll_hz: 300_000_000,
            configured_pll_hz: 450_000_000,
            chip_overrides: vec![(5, 475_000_000)],
            ramp_hold: hold,
            ..params()
        }
    }

    const MHZ: u32 = 1_000_000;
    /// The clock writes of one full ramp from 300 to 450 MHz.
    fn full_ramp() -> Vec<(Option<u8>, u32)> {
        vec![
            (None, 350 * MHZ),
            (None, 400 * MHZ),
            (None, 450 * MHZ),
            (Some(5), 475 * MHZ),
        ]
    }

    struct Rig {
        thread: S9HashThread,
        join: JoinHandle<()>,
        sim: Sim,
        stop: Arc<AtomicBool>,
        telemetry: Arc<Mutex<ChainTelemetry>>,
        faults: Arc<Mutex<Vec<String>>>,
    }

    fn rig(sim: Sim) -> Rig {
        rig_with(params(), sim)
    }

    fn rig_with(params: ChainParams, sim: Sim) -> Rig {
        *sim.last_temp.lock() = Some(cool());
        let telemetry = Arc::new(Mutex::new(ChainTelemetry::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let faults = Arc::new(Mutex::new(Vec::new()));
        let f = Arc::clone(&faults);
        let (thread, join) = S9HashThread::spawn(
            params,
            sim.clone(),
            Arc::clone(&telemetry),
            Arc::clone(&stop),
            Box::new(move |_, reason| f.lock().push(reason.to_string())),
        )
        .unwrap();
        Rig {
            thread,
            join,
            sim,
            stop,
            telemetry,
            faults,
        }
    }

    async fn wait_for(what: &str, cond: impl Fn() -> bool) {
        for _ in 0..500 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn chip_difficulty_change_writes_ticket_mask_once() {
        let rig = rig(Sim::default());
        assert_eq!(rig.telemetry.lock().chip_difficulty, 64);
        let tune = rig.thread.tune_handle();
        tune.send(TuneCommand::SetChipDifficulty(16)).unwrap();
        let telemetry = Arc::clone(&rig.telemetry);
        wait_for("difficulty 16", || telemetry.lock().chip_difficulty == 16).await;
        // Asking again for the current difficulty is a no-op.
        tune.send(TuneCommand::SetChipDifficulty(16)).unwrap();
        tune.send(TuneCommand::SetChipDifficulty(64)).unwrap();
        wait_for("difficulty 64", || telemetry.lock().chip_difficulty == 64).await;
        let expected = vec![
            bm1387::ticket_mask(16).unwrap(),
            bm1387::ticket_mask(64).unwrap(),
        ];
        assert_eq!(*rig.sim.masks.lock(), expected);
        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
    }

    #[tokio::test]
    async fn restart_command_restarts_only_this_board_and_keeps_its_loop() {
        let rig = rig(Sim::default());
        let tune = rig.thread.tune_handle();
        tune.send(TuneCommand::SetChipDifficulty(16)).unwrap();
        let telemetry = Arc::clone(&rig.telemetry);
        wait_for("difficulty 16", || telemetry.lock().chip_difficulty == 16).await;
        tune.send(TuneCommand::Restart {
            off: Duration::from_millis(10),
            pll_hz: 300_000_000,
        })
        .unwrap();
        // It comes back at the difficulty the restart programmed.
        wait_for("difficulty 64", || telemetry.lock().chip_difficulty == 64).await;
        // Never above the configured clock (250 MHz here), so no ramp.
        assert_eq!(
            *rig.sim.restarts.lock(),
            vec![(Duration::from_millis(10), 250_000_000)]
        );
        assert!(rig.sim.clocks.lock().is_empty());
        assert!(!rig.sim.powered_off.load(Ordering::SeqCst));
        assert!(telemetry.lock().running);
        assert!(rig.faults.lock().is_empty());
        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
    }

    /// Starts work on `rig` once its sensor has been read.
    async fn start_work(rig: &mut Rig) {
        wait_for("first temperature", || {
            rig.telemetry.lock().temperature.is_some()
        })
        .await;
        let (task, _shares) = block_task(MASK2, 1);
        rig.thread.update_task(task).await.unwrap();
    }

    #[tokio::test]
    async fn a_board_start_ramps_its_clock_and_sets_chip_overrides_only_at_the_end() {
        let mut rig = rig_with(
            ramp_params(Duration::from_millis(20)),
            Sim {
                max_works: 1000,
                ..Default::default()
            },
        );
        assert_eq!(rig.telemetry.lock().ramp_mhz, Some(300));
        // No work, no steps: only hashing time counts.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(rig.sim.clocks.lock().is_empty());
        start_work(&mut rig).await;
        let telemetry = Arc::clone(&rig.telemetry);
        wait_for("ramp done", || telemetry.lock().ramp_mhz.is_none()).await;
        // 50 MHz steps at the configured voltage, the override last.
        assert_eq!(*rig.sim.clocks.lock(), full_ramp());
        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
    }

    #[tokio::test]
    async fn a_restart_comes_back_at_300_mhz_and_ramps_again() {
        let mut rig = rig_with(
            ramp_params(Duration::from_millis(20)),
            Sim {
                max_works: 1000,
                ..Default::default()
            },
        );
        start_work(&mut rig).await;
        let telemetry = Arc::clone(&rig.telemetry);
        wait_for("first ramp", || telemetry.lock().ramp_mhz.is_none()).await;
        rig.sim.clocks.lock().clear();
        rig.thread
            .tune_handle()
            .send(TuneCommand::Restart {
                off: Duration::from_millis(10),
                pll_hz: 450 * MHZ,
            })
            .unwrap();
        let sim = rig.sim.clone();
        wait_for("restart", || !sim.restarts.lock().is_empty()).await;
        wait_for("second ramp", || sim.clocks.lock().len() == 4).await;
        assert_eq!(
            *rig.sim.restarts.lock(),
            vec![(Duration::from_millis(10), 300 * MHZ)]
        );
        assert_eq!(*rig.sim.clocks.lock(), full_ramp());
        assert_eq!(telemetry.lock().ramp_mhz, None);
        // The slow restart asks for 300 MHz: no ramp, no overrides (the
        // autotuner steps it up with checked windows).
        rig.sim.clocks.lock().clear();
        rig.thread
            .tune_handle()
            .send(TuneCommand::Restart {
                off: Duration::from_millis(10),
                pll_hz: 300 * MHZ,
            })
            .unwrap();
        wait_for("slow restart", || sim.restarts.lock().len() == 2).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(rig.sim.clocks.lock().is_empty());
        assert_eq!(telemetry.lock().ramp_mhz, None);
        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
    }

    #[tokio::test]
    async fn a_board_configured_at_300_mhz_or_less_has_no_ramp() {
        let mut rig = rig(Sim {
            max_works: 1000,
            ..Default::default()
        });
        assert_eq!(rig.telemetry.lock().ramp_mhz, None);
        start_work(&mut rig).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(rig.sim.clocks.lock().is_empty());
        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
    }

    #[tokio::test]
    async fn a_stop_during_the_ramp_powers_the_board_off_promptly() {
        let mut rig = rig_with(
            ramp_params(Duration::from_secs(10)),
            Sim {
                max_works: 1000,
                ..Default::default()
            },
        );
        start_work(&mut rig).await;
        assert_eq!(rig.telemetry.lock().ramp_mhz, Some(300));
        let asked = Instant::now();
        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
        assert!(asked.elapsed() < Duration::from_secs(1));
        assert!(rig.sim.powered_off.load(Ordering::SeqCst));
        assert!(rig.sim.clocks.lock().is_empty());
        assert_eq!(rig.telemetry.lock().ramp_mhz, None);
    }

    #[tokio::test]
    async fn an_overheating_board_shuts_down_during_the_ramp() {
        let mut rig = rig_with(
            ramp_params(Duration::from_secs(10)),
            Sim {
                max_works: 1000,
                ..Default::default()
            },
        );
        start_work(&mut rig).await;
        rig.sim.temps.lock().push_back(Some(Temperature {
            local: Measurement::Ok(50.0),
            remote: Measurement::Ok(86.0),
            die_estimated: false,
        }));
        rig.join.join().unwrap();
        assert!(rig.sim.powered_off.load(Ordering::SeqCst));
        assert_eq!(rig.faults.lock().len(), 1);
        assert!(rig.sim.clocks.lock().is_empty());
    }

    #[tokio::test]
    async fn failed_restart_turns_this_board_off_without_a_rig_fault() {
        let rig = rig(Sim {
            fail_restart: true,
            ..Default::default()
        });
        rig.thread
            .tune_handle()
            .send(TuneCommand::Restart {
                off: Duration::from_millis(10),
                pll_hz: 450_000_000,
            })
            .unwrap();
        rig.join.join().unwrap();
        assert!(rig.sim.powered_off.load(Ordering::SeqCst));
        // The fault hook stops every board and forces the fans; a failed
        // restart must not call it.
        assert!(rig.faults.lock().is_empty());
        let t = rig.telemetry.lock();
        assert!(!t.running);
        assert!(
            t.fault
                .as_deref()
                .unwrap_or_default()
                .contains("restart failed")
        );
        assert!(!rig.stop.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_stop_during_the_restart_off_time_exits_promptly_with_the_supply_off() {
        let rig = rig(Sim::default());
        rig.thread
            .tune_handle()
            .send(TuneCommand::Restart {
                off: Duration::from_secs(60),
                pll_hz: 450_000_000,
            })
            .unwrap();
        // Let the hash loop reach the off time, then ask it to stop.
        while rig.sim.restarts.lock().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let asked = std::time::Instant::now();
        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "{:?}",
            asked.elapsed()
        );
        assert!(rig.sim.powered_off.load(Ordering::SeqCst));
        let t = rig.telemetry.lock();
        assert!(!t.running);
        assert!(t.fault.is_none(), "a stop is not a failed restart");
        assert!(rig.faults.lock().is_empty());
    }

    #[test]
    fn nominal_hashrate() {
        // 250 MHz * 63 chips * 114 cores.
        assert_eq!(u64::from(params().nominal_hashrate()), 1_795_500_000_000);
    }

    #[tokio::test]
    async fn real_nonce_flows_to_scheduler_as_verified_share() {
        let mut rig = rig(Sim {
            max_works: 3,
            ..Default::default()
        });
        let mut events = rig.thread.take_event_receiver().unwrap();
        rig.thread.configure().await.unwrap();
        match events.recv().await {
            Some(HashThreadEvent::ExpectedHashRate(r)) => {
                assert_eq!(u64::from(r), 1_795_500_000_000)
            }
            other => panic!("unexpected event {other:?}"),
        }
        let (task, mut shares) = block_task(MASK2, 1);
        wait_for("first temperature", || {
            rig.telemetry.lock().temperature.is_some()
        })
        .await;
        assert!(rig.thread.update_task(task).await.unwrap().is_none());
        let pushed = Arc::clone(&rig.sim.pushed);
        wait_for("work", || pushed.lock().len() == 3).await;
        let first = rig.sim.pushed.lock()[0].clone();
        assert_eq!(first.len(), 36);
        // Work IDs start after the opencore work, in steps of 4.
        assert_eq!(first[0], 114 << 2);
        // The chip reports the block's nonce on midstate 3.
        rig.sim
            .nonces
            .lock()
            .push_back((block_881423::NONCE, (first[0] | 3) << 8));
        // And a garbage nonce, which must not become a share.
        rig.sim
            .nonces
            .lock()
            .push_back((0x1234_5678, (first[0] | 1) << 8));
        let share = tokio::time::timeout(Duration::from_secs(2), shares.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(share.hash, *block_881423::BLOCK_HASH);
        assert_eq!(share.version, *block_881423::VERSION);
        let telemetry = Arc::clone(&rig.telemetry);
        wait_for("status", || telemetry.lock().hw_errors == 1).await;
        assert_eq!(rig.telemetry.lock().valid_nonces, 1);
        assert!(rig.thread.status().is_active);

        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
        assert!(rig.sim.powered_off.load(Ordering::SeqCst));
        assert!(rig.faults.lock().is_empty());
        assert!(!rig.telemetry.lock().running);
    }

    #[tokio::test]
    async fn duplicate_nonces_are_not_hardware_errors() {
        let mut rig = rig(Sim {
            max_works: 40,
            ..Default::default()
        });
        wait_for("first temperature", || {
            rig.telemetry.lock().temperature.is_some()
        })
        .await;
        let (task, mut shares) = block_task(MASK2, 1);
        rig.thread.update_task(task.clone()).await.unwrap();
        let pushed = Arc::clone(&rig.sim.pushed);
        wait_for("work", || pushed.lock().len() >= 3).await;
        let first = rig.sim.pushed.lock()[0].clone();
        let block_nonce = (block_881423::NONCE, (first[0] | 3) << 8);
        {
            let mut nonces = rig.sim.nonces.lock();
            nonces.push_back(block_nonce);
            // The same nonce reported again for the same work and midstate.
            nonces.push_back(block_nonce);
            // A nonce that does not hash low: a genuine hardware error.
            nonces.push_back((0x1234_5678, (first[0] | 1) << 8));
        }
        let share = tokio::time::timeout(Duration::from_secs(2), shares.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(share.nonce, block_881423::NONCE);
        let telemetry = Arc::clone(&rig.telemetry);
        wait_for("counters", || {
            let t = telemetry.lock();
            t.hw_errors == 1 && t.valid_nonces == 1
        })
        .await;
        // The duplicate is dropped: no second share, no hardware error.
        assert!(shares.try_recv().is_err());
        assert_eq!(rig.thread.status().hardware_errors, 1);

        // Re-sending the same job keeps the search space going instead of
        // restarting it: no later work repeats an earlier frame.
        rig.thread.update_task(task.clone()).await.unwrap();
        wait_for("more work", || rig.sim.pushed.lock().len() >= 12).await;
        let frames: Vec<Vec<u32>> = rig.sim.pushed.lock().clone();
        for i in 0..frames.len() {
            assert_eq!(frames[i][0], (114 + i as u32) << 2);
            for j in i + 1..frames.len() {
                assert_ne!(frames[i][1..], frames[j][1..], "works {i} and {j} repeat");
            }
        }

        // A different job does restart generation from its own space.
        let mut other = task.clone();
        let mut template = (*other.template).clone();
        template.id = "another-job".into();
        other.template = Arc::new(template);
        rig.thread.update_task(other).await.unwrap();

        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
    }

    #[tokio::test]
    async fn replace_flushes_and_idle_stops_work() {
        let mut rig = rig(Sim {
            max_works: 2,
            ..Default::default()
        });
        wait_for("first temperature", || {
            rig.telemetry.lock().temperature.is_some()
        })
        .await;
        let (task, _shares) = block_task(MASK2, 1);
        rig.thread.update_task(task.clone()).await.unwrap();
        assert_eq!(rig.sim.flushes.load(Ordering::SeqCst), 0);
        let old = rig.thread.replace_task(task).await.unwrap();
        assert!(old.is_some());
        assert_eq!(rig.sim.flushes.load(Ordering::SeqCst), 1);
        assert!(rig.thread.go_idle().await.unwrap().is_some());
        assert_eq!(rig.sim.flushes.load(Ordering::SeqCst), 2);
        assert!(!rig.thread.status().is_active);
        // Dropping the handle ends the loop and powers the board off.
        drop(rig.thread);
        rig.join.join().unwrap();
        assert!(rig.sim.powered_off.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn rejects_jobs_without_version_rolling() {
        let mut rig = rig(Sim::default());
        wait_for("first temperature", || {
            rig.telemetry.lock().temperature.is_some()
        })
        .await;
        let (task, _shares) = block_task(0, 1);
        let err = rig.thread.update_task(task).await.unwrap_err();
        assert!(err.to_string().contains("version-rolling"));
        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
    }

    #[tokio::test]
    async fn over_temperature_shuts_chain_down() {
        let sim = Sim {
            max_works: 1000,
            ..Default::default()
        };
        let mut rig = rig(sim);
        let mut events = rig.thread.take_event_receiver().unwrap();
        wait_for("first temperature", || {
            rig.telemetry.lock().temperature.is_some()
        })
        .await;
        let (task, _shares) = block_task(MASK2, 1);
        rig.thread.update_task(task).await.unwrap();
        rig.sim.temps.lock().push_back(Some(Temperature {
            local: Measurement::Ok(50.0),
            remote: Measurement::Ok(86.0),
            die_estimated: false,
        }));
        rig.join.join().unwrap();
        assert!(rig.sim.powered_off.load(Ordering::SeqCst));
        let faults = rig.faults.lock().clone();
        assert_eq!(faults.len(), 1);
        assert!(faults[0].contains("ASIC die at 86.0 C"), "{faults:?}");
        assert!(rig.telemetry.lock().fault.is_some());
        // Event channel closes so the scheduler drops the thread.
        while events.recv().await.is_some() {}
        assert!(rig.thread.go_idle().await.is_err());
    }

    #[tokio::test]
    async fn lost_sensor_shuts_chain_down() {
        let rig = rig(Sim::default());
        wait_for("first temperature", || {
            rig.telemetry.lock().temperature.is_some()
        })
        .await;
        *rig.sim.last_temp.lock() = None;
        rig.join.join().unwrap();
        assert!(rig.sim.powered_off.load(Ordering::SeqCst));
        assert!(rig.faults.lock()[0].contains("failed 5 reads"));
    }

    #[tokio::test]
    async fn tracks_per_chip_valid_duplicate_and_hw_error_stats() {
        let mut rig = rig(Sim {
            max_works: 4,
            ..Default::default()
        });
        wait_for("first temperature", || {
            rig.telemetry.lock().temperature.is_some()
        })
        .await;
        let (task, _shares) = block_task(MASK2, 1);
        rig.thread.update_task(task).await.unwrap();
        wait_for("work pushed", || !rig.sim.pushed.lock().is_empty()).await;
        let first_word = rig.sim.pushed.lock()[0][0];
        let valid_chip = usize::from(CoreAddress::from_nonce(block_881423::NONCE).chip);
        // Bogus nonce targeting chip 7 (bits 7..=2 = 7 -> 7 << 2 = 28).
        let bad_nonce = 7u32 << 2;
        {
            let mut nonces = rig.sim.nonces.lock();
            nonces.push_back((block_881423::NONCE, (first_word | 3) << 8));
            nonces.push_back((block_881423::NONCE, (first_word | 3) << 8));
            nonces.push_back((bad_nonce, (first_word | 1) << 8));
        }
        wait_for("chip counters synced", || {
            let tel = rig.telemetry.lock();
            tel.chips[valid_chip].valid_nonces == 1
                && tel.chips[valid_chip].duplicates == 1
                && tel.chips[7].hw_errors == 1
        })
        .await;
        rig.stop.store(true, Ordering::SeqCst);
        rig.join.join().unwrap();
    }
}
