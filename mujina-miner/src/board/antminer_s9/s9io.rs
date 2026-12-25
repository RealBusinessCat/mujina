// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9, and from the zynq-io-am1-s9 s9io 0.2 register map,
//   README and VHDL source; all GPL-3.0-or-later)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors
//
// Modified by RealBusinessCat and Mujina contributors, 2026-12: written
// in Rust for Mujina. The deferred work-FIFO reset handling in
// reset_work_fifos (added 2026-12-21) follows the reset behaviour of the
// s9io 0.2 VHDL (s9io_core.vhd).

//! Driver for the s9io FPGA IP core that talks to one BM1387 chain.
//!
//! Register offsets and bit fields follow the s9io register map
//! (`fpga-io/map.svd` and README of Braiins' GPL-3.0-or-later
//! `zynq-io-am1-s9` design). Each of the four windows is its own UIO
//! device, so offsets below are relative to the window base.

use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::uio::{self, ChainWindow, Mmio, UioDeviceInfo};
use crate::asic::bm1387::{ChipAddress, Command, RegisterResponse};

/// Reference clock for s9io 0.x and for the verified UART baud divisor math.
///
/// On s9io 1.x bitstreams whose PL clock FCLK0 runs at 100 MHz, the UART
/// base divisor of 4 against 50 MHz produces the exact same divisors as
/// base divisor 8 against 100 MHz (107 at 115,740 Bd, 7 at 1,562,500 Bd).
pub const IP_CORE_CLK_HZ: u32 = 50_000_000;

/// Clock of the s9io 1.x `WORK_TIME` counter (100 MHz PL clock FCLK0).
///
/// Unlike the UART baud math above, `WORK_TIME` counts FCLK0 ticks directly.
/// Computing ticks against 50 MHz on a 100 MHz PL clock halves the work
/// interval and preempts every work halfway through the chips' nonce sweep.
pub const IP_CORE_V1_WORK_TIME_CLK_HZ: u32 = 100_000_000;

/// Base divisor in front of the s9io baud counter for s9io 0.x.
pub const IP_CORE_BASE_BAUD_DIV: u32 = 16;

/// Base divisor in front of the s9io baud counter for s9io 1.x.
pub const IP_CORE_V1_BASE_BAUD_DIV: u32 = 4;

/// `common` window registers.
pub mod common {
    pub const VERSION: usize = 0x00;
    pub const BUILD_ID: usize = 0x04;
    pub const CTRL: usize = 0x08;
    pub const STAT: usize = 0x0c;
    pub const BAUD: usize = 0x10;
    pub const WORK_TIME: usize = 0x14;
    pub const ERR_COUNTER: usize = 0x18;

    /// CTRL: clear the CRC error counter.
    pub const CTRL_ERR_CNT_CLEAR: u32 = 1 << 0;
    /// CTRL: log2 of the number of midstates per work (bits 2:1).
    pub const CTRL_MIDSTATE_CNT_SHIFT: u32 = 1;
    pub const CTRL_MIDSTATE_CNT_MASK: u32 = 0b11 << CTRL_MIDSTATE_CNT_SHIFT;
    /// CTRL: enable the IP core. Disabling it hard-resets all buffers.
    pub const CTRL_ENABLE: u32 = 1 << 3;
    /// CTRL: BM1391/BM1397 mode; must stay clear for BM1387.
    pub const CTRL_BM139X: u32 = 1 << 4;

    /// Only the low 12 bits of BAUD are used.
    pub const BAUD_MASK: u32 = 0x0fff;
}

/// `cmd-rx` window registers (command TX and RX FIFOs).
pub mod cmd {
    pub const RX_FIFO: usize = 0x00;
    pub const TX_FIFO: usize = 0x04;
    pub const CTRL: usize = 0x08;
    pub const STAT: usize = 0x0c;

    pub const CTRL_RST_RX_FIFO: u32 = 1 << 0;
    pub const CTRL_RST_TX_FIFO: u32 = 1 << 1;
    pub const CTRL_IRQ_EN: u32 = 1 << 2;

    pub const STAT_RX_EMPTY: u32 = 1 << 0;
    pub const STAT_RX_FULL: u32 = 1 << 1;
    pub const STAT_TX_EMPTY: u32 = 1 << 2;
    pub const STAT_TX_FULL: u32 = 1 << 3;
    pub const STAT_IRQ_PEND: u32 = 1 << 4;
}

/// `work-rx` window registers (nonce FIFO).
pub mod work_rx {
    pub const FIFO: usize = 0x00;
    pub const CTRL: usize = 0x08;
    pub const STAT: usize = 0x0c;

    pub const CTRL_RST_RX_FIFO: u32 = 1 << 0;
    pub const CTRL_IRQ_EN: u32 = 1 << 2;

    pub const STAT_RX_EMPTY: u32 = 1 << 0;
    pub const STAT_RX_FULL: u32 = 1 << 1;
    pub const STAT_IRQ_PEND: u32 = 1 << 4;
}

/// `work-tx` window registers (work FIFO).
pub mod work_tx {
    pub const FIFO: usize = 0x04;
    pub const CTRL: usize = 0x08;
    pub const STAT: usize = 0x0c;
    pub const IRQ_THR: usize = 0x10;
    pub const LAST_ID: usize = 0x14;

    pub const CTRL_RST_TX_FIFO: u32 = 1 << 1;
    pub const CTRL_IRQ_EN: u32 = 1 << 2;

    pub const STAT_TX_EMPTY: u32 = 1 << 2;
    pub const STAT_TX_FULL: u32 = 1 << 3;
    pub const STAT_IRQ_PEND: u32 = 1 << 4;
}

/// Decoded `VERSION` register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpCoreVersion {
    /// Bits 31:28, 0 = Antminer.
    pub miner_type: u8,
    /// Bits 27:20, 9 = S9.
    pub model: u8,
    /// Bits 15:12.
    pub major: u8,
    /// Bits 11:8.
    pub minor: u8,
    /// Bits 7:0.
    pub patch: u8,
}

impl IpCoreVersion {
    pub fn from_reg(value: u32) -> Self {
        Self {
            miner_type: ((value >> 28) & 0xf) as u8,
            model: ((value >> 20) & 0xff) as u8,
            major: ((value >> 12) & 0xf) as u8,
            minor: ((value >> 8) & 0xf) as u8,
            patch: (value & 0xff) as u8,
        }
    }

    /// Whether this is an s9io core for the Antminer S9.
    pub fn is_antminer_s9(&self) -> bool {
        self.miner_type == 0 && self.model == 9
    }

    /// Base divisor in front of the s9io baud counter for this core:
    /// `baud = IP_CORE_CLK_HZ / (base_baud_div * (divisor + 1))`.
    ///
    /// s9io 0.x oversamples the UART 16x, so its base divisor is 16.
    /// s9io 1.x (major >= 1) changed the UART oversampling to 4x, so its
    /// base divisor is 4. Using 16 on a 1.x core runs the UART four
    /// times too fast: on a live s9io 1.0.2 board, bosminer writes
    /// divisor 7 for 1,562,500 baud, which only fits a base divisor of 4.
    pub fn base_baud_div(self) -> u32 {
        if self.major >= 1 {
            IP_CORE_V1_BASE_BAUD_DIV
        } else {
            IP_CORE_BASE_BAUD_DIV
        }
    }

    /// Clock frequency driving the `WORK_TIME` counter on this s9io version.
    ///
    /// s9io 0.x runs on a 50 MHz PL clock; s9io 1.x (major >= 1) runs on a
    /// 100 MHz PL clock.
    pub fn work_time_clk_hz(self) -> u32 {
        if self.major >= 1 {
            IP_CORE_V1_WORK_TIME_CLK_HZ
        } else {
            IP_CORE_CLK_HZ
        }
    }

    /// Whether this core uses a register map this driver was checked
    /// against: 0.2 (the published reference) or 1.0, which keeps the
    /// same offsets and bit fields and only changes the baud divisor.
    pub fn is_known_register_map(&self) -> bool {
        matches!((self.major, self.minor), (0, 2) | (1, 0))
    }
}

impl fmt::Display for IpCoreVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = if self.miner_type == 0 {
            "Antminer"
        } else {
            "unknown miner"
        };
        write!(
            f,
            "{}.{}.{} for {} S{}",
            self.major, self.minor, self.patch, kind, self.model
        )
    }
}

/// Computes the CTRL register value with a new midstate count (log2).
pub fn ctrl_with_midstates(ctrl: u32, midstate_log2: u8) -> u32 {
    (ctrl & !common::CTRL_MIDSTATE_CNT_MASK)
        | ((u32::from(midstate_log2) << common::CTRL_MIDSTATE_CNT_SHIFT)
            & common::CTRL_MIDSTATE_CNT_MASK)
}

/// Builds IDs are Unix timestamps; anything outside 2019..2038 means no
/// bitstream answered.
pub fn build_id_is_plausible(build_id: u32) -> bool {
    build_id > 1_546_300_800 && build_id < 0x8000_0000
}

/// Timeout for TX FIFO space and drain.
const TX_TIMEOUT: Duration = Duration::from_millis(500);

/// Longest wait for a work FIFO reset to be applied. The core applies it
/// at the next `WORK_TIME` pulse, at most ~19 ms away (4 midstates at the
/// slowest accepted 100 MHz chip clock on s9io 1.x).
const FIFO_RESET_TIMEOUT: Duration = Duration::from_millis(250);

/// Poll interval while waiting on FIFO status.
const POLL_INTERVAL: Duration = Duration::from_micros(500);

/// Command TX/RX FIFO register window of one s9io core (`chainN-cmd-rx`).
///
/// Separate from the work FIFOs so a background temperature poller can run
/// slow BM1387 I2C register transactions without stalling work submission.
pub struct S9ioCmd {
    chain: u8,
    cmd: Mmio,
}

impl S9ioCmd {
    pub fn stat(&self) -> u32 {
        self.cmd.read(cmd::STAT)
    }

    pub fn reset_fifos(&self) {
        self.cmd
            .write(cmd::CTRL, cmd::CTRL_RST_RX_FIFO | cmd::CTRL_RST_TX_FIFO);
    }

    fn wait_for(&self, what: &str, timeout: Duration, cond: impl Fn(&Self) -> bool) -> Result<()> {
        let start = Instant::now();
        while !cond(self) {
            if start.elapsed() > timeout {
                bail!("chain {}: timed out waiting for {what}", self.chain);
            }
            thread::sleep(POLL_INTERVAL);
        }
        Ok(())
    }

    /// Queue a command. With `wait`, block until it has been sent.
    pub fn send_command(&self, command: &Command, wait: bool) -> Result<()> {
        for word in command.to_fifo_words()? {
            self.wait_for("command TX FIFO space", TX_TIMEOUT, |s| {
                s.stat() & cmd::STAT_TX_FULL == 0
            })?;
            self.cmd.write(cmd::TX_FIFO, word);
        }
        if wait {
            self.wait_for("command TX FIFO to drain", TX_TIMEOUT, |s| {
                s.stat() & cmd::STAT_TX_EMPTY != 0
            })?;
        }
        Ok(())
    }

    fn read_cmd_word(&self, timeout: Duration) -> Option<u32> {
        let start = Instant::now();
        loop {
            if self.stat() & cmd::STAT_RX_EMPTY == 0 {
                return Some(self.cmd.read(cmd::RX_FIFO));
            }
            if start.elapsed() > timeout {
                return None;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Receive one register response, or `None` if nothing arrives in time.
    pub fn recv_response(&self, timeout: Duration) -> Result<Option<RegisterResponse>> {
        let Some(word1) = self.read_cmd_word(timeout) else {
            return Ok(None);
        };
        // Each response is two words; a missing second word is a framing
        // error in the core.
        let Some(word2) = self.read_cmd_word(timeout) else {
            bail!("chain {}: command RX FIFO framing error", self.chain);
        };
        Ok(Some(RegisterResponse::from_fifo_words(word1, word2)))
    }

    /// Sends a register read and collect every response until the line has
    /// been quiet for `timeout`.
    pub fn query(&self, command: &Command, timeout: Duration) -> Result<Vec<RegisterResponse>> {
        self.send_command(command, false)?;
        let mut responses = Vec::new();
        while let Some(r) = self.recv_response(timeout)? {
            responses.push(r);
            if responses.len() > 256 {
                bail!("chain {}: runaway command responses", self.chain);
            }
        }
        Ok(responses)
    }

    /// Reads `register` from one chip: a unicast `GET_STATUS` answered by
    /// exactly that chip, so the first reply is the answer. Much faster
    /// than [`Self::query`], which waits for the line to go quiet.
    pub fn read_register(&self, chip: ChipAddress, register: u8, timeout: Duration) -> Result<u32> {
        if chip.is_broadcast() {
            bail!("chain {}: read_register needs a single chip", self.chain);
        }
        self.send_command(
            &Command::GetStatus {
                address: chip,
                register,
            },
            false,
        )?;
        match self.recv_response(timeout)? {
            Some(r) => Ok(r.value),
            None => bail!(
                "chain {}: chip {:#04x} did not answer a read of register {register:#04x}",
                self.chain,
                chip.hw_addr()
            ),
        }
    }

    /// Writes `value` to `register` on one chip or all chips and waits until
    /// the command has left the FPGA.
    pub fn write_register(&self, address: ChipAddress, register: u8, value: u32) -> Result<()> {
        self.send_command(
            &Command::SetConfig {
                address,
                register,
                value,
            },
            true,
        )
    }

    /// Discard any responses still sitting in the RX FIFO.
    pub fn flush_responses(&self) -> Result<usize> {
        let mut n = 0;
        while self.recv_response(Duration::from_millis(1))?.is_some() {
            n += 1;
        }
        Ok(n)
    }
}

/// One s9io core: the four register windows of a hashboard connector.
pub struct S9ioChain {
    chain: u8,
    common: Mmio,
    cmd: Option<S9ioCmd>,
    work_rx: Mmio,
    work_tx: Mmio,
}

impl S9ioChain {
    /// Maps the four windows of the core behind connector `chain`.
    pub fn open(devices: &[UioDeviceInfo], chain: u8) -> Result<Self> {
        let open = |w: ChainWindow| -> Result<Mmio> {
            let name = w.uio_name(chain);
            let info = uio::find(devices, &name)
                .with_context(|| format!("UIO device {name} not found"))?;
            Mmio::open(info)
        };
        Ok(Self {
            chain,
            common: open(ChainWindow::Common)?,
            cmd: Some(S9ioCmd {
                chain,
                cmd: open(ChainWindow::CmdRx)?,
            }),
            work_rx: open(ChainWindow::WorkRx)?,
            work_tx: open(ChainWindow::WorkTx)?,
        })
    }

    /// Detach the command window so a dedicated thread (temperature poller)
    /// can access chip registers without blocking the work FIFOs.
    pub fn take_cmd(&mut self) -> Option<S9ioCmd> {
        self.cmd.take()
    }

    /// Maps the command window again after the one taken by [`take_cmd`]
    /// was dropped (the temperature poller stopped), so a restarted chain
    /// can be enumerated.
    pub fn reattach_cmd(&mut self, devices: &[UioDeviceInfo]) -> Result<()> {
        if self.cmd.is_some() {
            return Ok(());
        }
        let name = ChainWindow::CmdRx.uio_name(self.chain);
        let info =
            uio::find(devices, &name).with_context(|| format!("UIO device {name} not found"))?;
        self.cmd = Some(S9ioCmd {
            chain: self.chain,
            cmd: Mmio::open(info)?,
        });
        Ok(())
    }

    fn cmd_port(&self) -> Result<&S9ioCmd> {
        self.cmd
            .as_ref()
            .with_context(|| format!("chain {}: command window already detached", self.chain))
    }

    pub fn chain(&self) -> u8 {
        self.chain
    }

    pub fn version(&self) -> IpCoreVersion {
        IpCoreVersion::from_reg(self.common.read(common::VERSION))
    }

    pub fn build_id(&self) -> u32 {
        self.common.read(common::BUILD_ID)
    }

    /// Raw `common` CTRL register, for diagnostics.
    pub fn ctrl(&self) -> u32 {
        self.common.read(common::CTRL)
    }

    /// Raw `cmd-rx` STAT register, for diagnostics.
    pub fn cmd_stat(&self) -> u32 {
        self.cmd.as_ref().map_or(0, S9ioCmd::stat)
    }

    /// Number of responses dropped for CRC mismatch.
    pub fn crc_errors(&self) -> u32 {
        self.common.read(common::ERR_COUNTER)
    }

    pub fn enable(&self) {
        self.common.modify(common::CTRL, |v| {
            (v | common::CTRL_ENABLE) & !common::CTRL_BM139X
        });
    }

    /// Disables the core, which also hard-resets its FIFOs.
    pub fn disable(&self) {
        self.common
            .modify(common::CTRL, |v| v & !common::CTRL_ENABLE);
    }

    pub fn set_midstate_count_log2(&self, log2: u8) {
        self.common
            .modify(common::CTRL, |v| ctrl_with_midstates(v, log2));
    }

    pub fn set_baud_divisor(&self, divisor: u32) {
        self.common.write(common::BAUD, divisor & common::BAUD_MASK);
    }

    pub fn baud_divisor(&self) -> u32 {
        self.common.read(common::BAUD) & common::BAUD_MASK
    }

    pub fn set_work_time(&self, ticks: u32) {
        self.common.write(common::WORK_TIME, ticks & 0x00ff_ffff);
    }

    /// Flush the command and work FIFOs. Interrupts stay disabled: this
    /// driver polls.
    pub fn reset_fifos(&self) {
        if let Some(cmd) = &self.cmd {
            cmd.reset_fifos();
        }
        self.work_rx.write(work_rx::CTRL, work_rx::CTRL_RST_RX_FIFO);
        self.work_tx.write(work_tx::CTRL, work_tx::CTRL_RST_TX_FIFO);
    }

    fn wait_for(&self, what: &str, timeout: Duration, cond: impl Fn(&Self) -> bool) -> Result<()> {
        let start = Instant::now();
        while !cond(self) {
            if start.elapsed() > timeout {
                bail!("chain {}: timed out waiting for {what}", self.chain);
            }
            thread::sleep(POLL_INTERVAL);
        }
        Ok(())
    }

    /// Queue a command. With `wait`, block until it has been sent.
    pub fn send_command(&self, command: &Command, wait: bool) -> Result<()> {
        self.cmd_port()?.send_command(command, wait)
    }

    /// Receive one register response, or `None` if nothing arrives in time.
    pub fn recv_response(&self, timeout: Duration) -> Result<Option<RegisterResponse>> {
        self.cmd_port()?.recv_response(timeout)
    }

    /// Sends a register read and collect every response until the line has
    /// been quiet for `timeout`.
    pub fn query(&self, command: &Command, timeout: Duration) -> Result<Vec<RegisterResponse>> {
        self.cmd_port()?.query(command, timeout)
    }

    /// Reads `register` from one chip: a unicast `GET_STATUS` answered by
    /// exactly that chip, so the first reply is the answer. Much faster
    /// than [`Self::query`], which waits for the line to go quiet.
    pub fn read_register(&self, chip: ChipAddress, register: u8, timeout: Duration) -> Result<u32> {
        self.cmd_port()?.read_register(chip, register, timeout)
    }

    /// Writes `value` to `register` on one chip or all chips and waits until
    /// the command has left the FPGA.
    pub fn write_register(&self, address: ChipAddress, register: u8, value: u32) -> Result<()> {
        self.cmd_port()?.write_register(address, register, value)
    }

    /// Clears the CRC error counter (`CTRL.ERR_CNT_CLEAR` is write-one).
    pub fn clear_crc_errors(&self) {
        self.common
            .modify(common::CTRL, |v| v | common::CTRL_ERR_CNT_CLEAR);
    }

    /// Flush both work FIFOs: queued work is dropped and unread nonces
    /// are discarded. Used when work is invalidated (new block, idle).
    ///
    /// The s9io core applies a FIFO reset only at its next `WORK_TIME`
    /// sync pulse and clears the reset bit once it has, so this waits for
    /// both bits to clear before returning. Writing work before then lets
    /// the late reset land between the words of a frame; the FPGA sends a
    /// work only once a whole frame is queued, so the leftover fragment
    /// stays forever and the FIFO never reads empty (open-core drain
    /// timeout). With the doubled `WORK_TIME` of s9io 1.x the reset can
    /// stay pending for up to ~4-5 ms, which made that race likely.
    pub fn reset_work_fifos(&self) {
        self.work_tx.write(work_tx::CTRL, work_tx::CTRL_RST_TX_FIFO);
        self.work_rx.write(work_rx::CTRL, work_rx::CTRL_RST_RX_FIFO);
        let pending = |s: &Self| {
            s.work_tx.read(work_tx::CTRL) & work_tx::CTRL_RST_TX_FIFO != 0
                || s.work_rx.read(work_rx::CTRL) & work_rx::CTRL_RST_RX_FIFO != 0
        };
        // Bounded: a disabled core never reaches a sync pulse. Callers
        // reset FIFOs only while the core is enabled.
        let _ = self.wait_for("work FIFO reset to apply", FIFO_RESET_TIMEOUT, |s| {
            !pending(s)
        });
    }

    /// Sets `WORK_TX_IRQ_THR`: `WORK_TX_STAT.IRQ_PEND` is raised while the
    /// work FIFO holds fewer than `words` words. This driver polls that
    /// flag (interrupts stay off) as "room for more work".
    pub fn set_work_tx_threshold(&self, words: u32) {
        self.work_tx.write(work_tx::IRQ_THR, words);
    }

    /// Whether the work FIFO has dropped below its threshold and wants
    /// another work frame.
    pub fn work_tx_wants_work(&self) -> bool {
        self.work_tx.read(work_tx::STAT) & work_tx::STAT_IRQ_PEND != 0
    }

    /// Whether the work FIFO is completely drained.
    pub fn work_tx_empty(&self) -> bool {
        self.work_tx.read(work_tx::STAT) & work_tx::STAT_TX_EMPTY != 0
    }

    /// Extended ID of the last work the FPGA sent to the chips.
    pub fn work_tx_last_id(&self) -> u32 {
        self.work_tx.read(work_tx::LAST_ID) & 0xffff
    }

    /// Queue one work frame. Callers only push after
    /// [`Self::work_tx_wants_work`], so the FIFO (2048 words) always has
    /// room; a full FIFO here means the core stopped sending.
    pub fn push_work(&self, words: &[u32]) -> Result<()> {
        for &word in words {
            self.wait_for("work TX FIFO space", TX_TIMEOUT, |s| {
                s.work_tx.read(work_tx::STAT) & work_tx::STAT_TX_FULL == 0
            })?;
            self.work_tx.write(work_tx::FIFO, word);
        }
        Ok(())
    }

    /// Pops one nonce frame (two words) from the work RX FIFO, if any.
    pub fn pop_nonce(&self) -> Result<Option<(u32, u32)>> {
        let empty = |s: &Self| s.work_rx.read(work_rx::STAT) & work_rx::STAT_RX_EMPTY != 0;
        if empty(self) {
            return Ok(None);
        }
        let word1 = self.work_rx.read(work_rx::FIFO);
        // The core stores both words of a frame together; give it a
        // moment anyway before calling it a framing error.
        self.wait_for(
            "second word of a nonce frame",
            Duration::from_millis(5),
            |s| !empty(s),
        )
        .with_context(|| format!("chain {}: work RX FIFO framing error", self.chain))?;
        let word2 = self.work_rx.read(work_rx::FIFO);
        Ok(Some((word1, word2)))
    }

    /// Raw `work-tx` and `work-rx` STAT registers, for diagnostics.
    pub fn work_stat(&self) -> (u32, u32) {
        (
            self.work_tx.read(work_tx::STAT),
            self.work_rx.read(work_rx::STAT),
        )
    }

    /// Discard any responses still sitting in the RX FIFO.
    pub fn flush_responses(&self) -> Result<usize> {
        self.cmd_port()?.flush_responses()
    }
}

impl Drop for S9ioChain {
    fn drop(&mut self) {
        self.disable();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_decoding() {
        // Reset value documented for s9io v0.2.
        let v = IpCoreVersion::from_reg(0x0090_0200);
        assert!(v.is_antminer_s9());
        assert_eq!((v.major, v.minor, v.patch), (0, 2, 0));
        assert_eq!(v.to_string(), "0.2.0 for Antminer S9");
        assert!(!IpCoreVersion::from_reg(0).is_antminer_s9());
        assert!(!IpCoreVersion::from_reg(0x1090_0200).is_antminer_s9());
    }

    #[test]
    fn base_baud_div_by_version() {
        use crate::asic::bm1387::uart_divisor;

        // s9io 1.0.2 as shipped in a live Braiins OS bitstream.
        let v1 = IpCoreVersion::from_reg(0x0090_1002);
        assert!(v1.is_antminer_s9());
        assert_eq!((v1.major, v1.minor, v1.patch), (1, 0, 2));
        assert_eq!(v1.base_baud_div(), 4);
        assert!(v1.is_known_register_map());
        assert_eq!(
            uart_divisor(115_740, IP_CORE_CLK_HZ, v1.base_baud_div()).unwrap(),
            (107, 115_740)
        );
        assert_eq!(
            uart_divisor(1_562_500, IP_CORE_CLK_HZ, v1.base_baud_div()).unwrap(),
            (7, 1_562_500)
        );

        let v0 = IpCoreVersion::from_reg(0x0090_0200);
        assert_eq!(v0.base_baud_div(), 16);
        assert!(v0.is_known_register_map());
        assert_eq!(
            uart_divisor(115_740, IP_CORE_CLK_HZ, v0.base_baud_div()).unwrap(),
            (26, 115_740)
        );
        assert_eq!(
            uart_divisor(1_562_500, IP_CORE_CLK_HZ, v0.base_baud_div()).unwrap(),
            (1, 1_562_500)
        );

        assert!(!IpCoreVersion::from_reg(0x0090_0300).is_known_register_map());
    }

    #[test]
    fn midstate_bits() {
        assert_eq!(ctrl_with_midstates(0, 0), 0);
        assert_eq!(ctrl_with_midstates(0, 2), 0b100);
        assert_eq!(ctrl_with_midstates(common::CTRL_ENABLE | 0b110, 1), 0b1010);
        // Values that do not fit stay inside the two-bit field.
        assert_eq!(
            ctrl_with_midstates(0, 7) & !common::CTRL_MIDSTATE_CNT_MASK,
            0
        );
    }

    #[test]
    fn register_bits_match_map() {
        assert_eq!(common::CTRL_ENABLE, 0x08);
        assert_eq!(common::CTRL_BM139X, 0x10);
        assert_eq!(cmd::STAT_RX_EMPTY | cmd::STAT_TX_EMPTY, 0x05); // reset value
        assert_eq!(work_rx::STAT_RX_EMPTY, 0x01); // reset value
        assert_eq!(work_tx::STAT_IRQ_PEND | work_tx::STAT_TX_EMPTY, 0x14); // reset value
    }

    #[test]
    fn build_id_window() {
        assert!(build_id_is_plausible(0x5D82_55F0)); // 2019-09-18
        assert!(!build_id_is_plausible(0));
        assert!(!build_id_is_plausible(0xffff_ffff));
    }

    #[test]
    fn fifo_reset_timeout_covers_longest_work_time() {
        use crate::asic::bm1387::work::{MidstateCount, work_time_ticks};

        // Slowest accepted chip clock (100 MHz) with the most midstates
        // gives the longest WORK_TIME period, i.e. the longest a FIFO
        // reset can stay pending before the core applies it.
        for clk in [IP_CORE_CLK_HZ, IP_CORE_V1_WORK_TIME_CLK_HZ] {
            let ticks = work_time_ticks(MidstateCount::FOUR, 100_000_000, clk);
            let period = Duration::from_secs_f64(f64::from(ticks) / f64::from(clk));
            assert!(
                FIFO_RESET_TIMEOUT >= period * 4,
                "{clk} Hz: period {period:?}"
            );
        }
        assert_eq!(work_tx::CTRL_RST_TX_FIFO, 1 << 1);
        assert_eq!(work_rx::CTRL_RST_RX_FIFO, 1 << 0);
    }

    #[test]
    fn work_time_clk_by_version() {
        use crate::asic::bm1387::work::{MidstateCount, work_time_ticks};

        let v0 = IpCoreVersion::from_reg(0x0090_0200);
        let v1 = IpCoreVersion::from_reg(0x0090_1002);
        assert_eq!(v0.work_time_clk_hz(), 50_000_000);
        assert_eq!(v1.work_time_clk_hz(), 100_000_000);

        // At 450 MHz with 4 midstates, s9io 1.x uses the 100 MHz PL clock
        // (4.194 ms = 419,430 ticks), fitting cleanly inside the 24-bit
        // WORK_TIME register across the entire 100-650 MHz range.
        let mc4 = MidstateCount::FOUR;
        assert_eq!(
            work_time_ticks(mc4, 450_000_000, v1.work_time_clk_hz()),
            419_430
        );
        assert_eq!(
            work_time_ticks(mc4, 375_000_000, v1.work_time_clk_hz()),
            503_316
        );
        assert_eq!(
            work_time_ticks(mc4, 450_000_000, v0.work_time_clk_hz()),
            209_715
        );
        assert!(work_time_ticks(mc4, 100_000_000, v1.work_time_clk_hz()) < 0x00ff_ffff);
    }
}
