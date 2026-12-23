# Mujina on the Antminer S9: overview

This page explains, in plain language, what the Antminer S9 port of
Mujina does, how each part works, how it was tested and what is still
missing. It is written for challenge reviewers and for anyone who wants
to run or build on the port. Step-by-step instructions are in the
[Antminer S9 guide](antminer-s9.md); the measurements are in
[Antminer S9 results](antminer-s9-results.md).

## Contents

- [What it is and why it matters](#what-it-is-and-why-it-matters)
- [Status at a glance](#status-at-a-glance)
- [What works](#what-works)
- [How it was tested](#how-it-was-tested)
- [Known limitations and next steps](#known-limitations-and-next-steps)

## What it is and why it matters

The Antminer S9 is one of the best-known Bitcoin miners of the last
decade, and it ships with closed firmware. This port lets Mujina, the
256 Foundation's open-source mining firmware, run directly on the S9's
own control board (a Xilinx Zynq-7010 with a 32-bit ARM CPU) and drive
all three stock hashboards (3 x 63 = 189 BM1387 chips).

No hardware has to be changed, and no chip or voltage controller
firmware is rewritten: Mujina talks to the existing FPGA design, the
hashboard voltage controllers, the fans and the temperature sensors
through standard Linux interfaces. The whole miner stays readable and
changeable, with no developer fee. An open-source port also keeps old
machines useful, and the S9 is the proof case for running Mujina on
older hardware.

## Status at a glance

| Area | Status |
|---|---|
| Hashing on all three hashboards | Works; every nonce is checked in software |
| Stability, fixed settings | 24-hour soak completed: 0 hardware errors, 0 rejected shares, no restarts |
| Efficiency, fixed settings | 75.9 J/TH at the wall over 24 hours (9.149 TH/s, 694.1 W) |
| Efficiency, autotuned | About 74.4 J/TH over 7 h 7 min after the tuner locked (interim); the 24-hour autotuned soak has not finished yet |
| Fan, thermal and power safety | Works; cutoff and fan logic covered by unit tests |
| Status web UI, JSON feed, Prometheus | Works; no login |
| Stratum V1 pools | Works on live pools |
| Fallback pool | Works; switching logic covered by unit tests |
| Stratum V2 | Implemented and tested against a mock pool; not yet run against a live pool |
| Booting without Braiins OS (SD card, NAND) | SD boot used for the measured runs; NAND installer run once on the live S9i, which then booted and mined from NAND; built-in backup and restore tested with mocks only |
| Hardware coverage | One Antminer S9i fully tested; one S9j hashboard hashed briefly in an early bring-up test; plain S9 (batch 6+) expected to work but untested |

## What works

Each item below says what the feature does, how it works, and where the
code lives. Paths are relative to the repository root.

### Driving the S9 control board

The S9's FPGA bitstream (Braiins' open-source `s9io` design) exposes
one serial engine per hashboard connector, plus a fan controller, as
memory-mapped register windows. Linux makes each window available as a
UIO device, which Mujina maps and reads and writes directly. The
hashboard voltage controllers (PIC16F1704 microcontrollers) sit on the
I2C bus; reset and plug-detect lines are sysfs GPIOs. The register maps
and protocols follow Braiins' GPL-3.0-or-later S9 work.

- UIO and FPGA registers:
  [`uio.rs`](../mujina-miner/src/board/antminer_s9/uio.rs),
  [`s9io.rs`](../mujina-miner/src/board/antminer_s9/s9io.rs)
- Voltage controllers, I2C and heartbeat:
  [`pic.rs`](../mujina-miner/src/board/antminer_s9/pic.rs),
  [`i2c.rs`](../mujina-miner/src/board/antminer_s9/i2c.rs),
  [`power.rs`](../mujina-miner/src/board/antminer_s9/power.rs)
- GPIOs and fans:
  [`gpio.rs`](../mujina-miner/src/board/antminer_s9/gpio.rs),
  [`fan.rs`](../mujina-miner/src/board/antminer_s9/fan.rs)

### BM1387 chip support

The BM1387 is older than the BM13xx chips Mujina already supported: it
uses a different command framing, steps chip addresses by four, and
takes work as host-computed SHA-256 midstates. A new driver encodes its
commands, register fields, PLL settings and work frames, and is tested
against known-good captures.

- [`mujina-miner/src/asic/bm1387/`](../mujina-miner/src/asic/bm1387/)

### Bring-up and chain enumeration

At start-up Mujina sets the fans, finds the plugged hashboards, powers
each one at a conservative 8.60 V, counts and addresses its 63 chips,
sets their clocks (250 MHz by default), switches the chain to its fast
baud rate and checks every chip still answers. A board is refused if
its voltage controller runs unknown firmware, if it does not have
exactly 63 BM1387 chips (unless repair boards are explicitly allowed),
or if no temperature sensor answers.

- [`mod.rs`](../mujina-miner/src/board/antminer_s9/mod.rs),
  [`chain.rs`](../mujina-miner/src/board/antminer_s9/chain.rs),
  [`sensor.rs`](../mujina-miner/src/board/antminer_s9/sensor.rs)
- Supported and refused models:
  [SUPPORTED_HARDWARE.md](../SUPPORTED_HARDWARE.md)

### Hashing with verified shares

Each hashboard gets its own thread that keeps the FPGA work queue full,
reads nonces back, and rebuilds and hashes the block header in software
before anything is sent to the pool. AsicBoost (four midstates per
work, using version rolling) is on by default. Duplicate nonces and
nonces that fail verification are counted separately from valid ones,
so they never inflate the reported hashrate. Fixing a work-queue
starvation problem raised the realized hashrate from about 7.8 to about
9.2 TH/s at the same clocks.

- [`thread.rs`](../mujina-miner/src/board/antminer_s9/thread.rs),
  [`work.rs`](../mujina-miner/src/board/antminer_s9/work.rs),
  [`asic/bm1387/work.rs`](../mujina-miner/src/asic/bm1387/work.rs)

### Safety

- **Fans first:** no hashboard is powered until enough fans report RPM.
  While hashing, a PI loop steers the fans toward a 70 °C target and
  never below 50 % duty.
- **Voltage controller check:** before a board gets any voltage, its
  PIC firmware version is read and must be the verified one.
- **Thermal cutoff:** each board's sensor is read every 2 s; at 85 °C
  die, 75 °C PCB, or five failed reads in a row, every board is powered
  off and the fans go to full speed. No chain starts hashing without a
  working temperature sensor.
- **Power guard:** each powered board keeps a heartbeat going to its
  voltage controller and is switched off on shutdown, on error and on
  drop. A start-up error after power-on turns that board off. If Mujina
  dies, the controller cuts power by itself about 10 s later.
- **Partial bring-up:** a chain that fails to start stays off while the
  others run.
- **Hard limits:** 7.95-9.2 V and 100-650 MHz. Out-of-range settings stop
  start-up with an error instead of being clamped. The voltage
  controller firmware is never rewritten.

Code: [`thermal.rs`](../mujina-miner/src/board/antminer_s9/thermal.rs),
[`power.rs`](../mujina-miner/src/board/antminer_s9/power.rs) and the
monitor loop in
[`mod.rs`](../mujina-miner/src/board/antminer_s9/mod.rs).

### Two-stage autotuner

The autotuner finds efficient settings on its own (with
`MUJINA_S9_AUTOTUNE=auto`), saves them and reuses them on later
boots. It tunes **chains first, then chips**, because all 63 chips on a
board share one supply voltage: pushing single chips harder tends to
brown out their neighbours.

1. **Stage 1** lowers each board's voltage in 50 mV steps down to the
   7.95 V floor, then raises the clock in 12.5 MHz steps at the lowest
   clean voltages. Every candidate is scored by the modeled wall
   efficiency of the whole miner, using a cautious hashrate estimate so
   a lucky measurement window cannot win.
2. **Stage 2** first finds chips that are weak at any clock, then trims
   chips that produce errors, gives lagging chips a trial trim that is
   kept only if it helps, and nudges strong chips up one verified step
   at a time. A final check reverts a board to its Stage 1 result if
   Stage 2 made it worse. The result is then locked, so the tuner stops
   hunting.

While tuning, the chips report nonces at a lower difficulty so each
measurement window has four times the samples. The web UI shows the
stage and lets you start over with **Force New Autotune**.

- [`autotuner.rs`](../mujina-miner/src/board/antminer_s9/autotuner.rs),
  power model in [`s9_power.rs`](../mujina-miner/src/board/s9_power.rs)
- Details: [Two-stage autotuner](antminer-s9.md#two-stage-autotuner)

### Power estimate

The S9 has no current sensor, so power is estimated from each board's
voltage, chip clocks and chip count plus fan duty. The model was
calibrated against a wall meter on the tested unit, and the autotuner
and the dashboard use the same model.

- [`s9_power.rs`](../mujina-miner/src/board/s9_power.rs)

### Status web UI, feeds and metrics

Mujina serves a small dashboard with everything embedded in the binary:
miner state, hashrate and efficiency with rolling 5-minute, 1-hour and
24-hour averages, per-board and per-chip health, pool and share
statistics, best share and blocks found, fan control, pool editing with
a reboot prompt, Force New Autotune, and a light / dark theme. The same
data is available as JSON (`/api/v1/feed`) for Home Assistant or
scripts, and as Prometheus metrics (`/metrics`). Pool settings saved
in the web UI are validated before they are written, so a saved value
cannot add extra lines to the settings file. The per-chain hashrates
on the dashboard and in the feed are not measured per chain: they are
the measured total split between the chains in proportion to their
clock speeds.

- UI: [`mujina-miner/src/api/ui/`](../mujina-miner/src/api/ui/) and
  [`ui.rs`](../mujina-miner/src/api/ui.rs)
- Feed, state model and metrics:
  [`feed.rs`](../mujina-miner/src/api/feed.rs); rolling averages:
  [`hashrate_history.rs`](../mujina-miner/src/api/hashrate_history.rs);
  records: [`records.rs`](../mujina-miner/src/api/records.rs)
- Pool, fan, autotune and reboot actions:
  [`control.rs`](../mujina-miner/src/api/control.rs); routing and
  security headers: [`server.rs`](../mujina-miner/src/api/server.rs)
- Details: [Web UI and live data
  feeds](antminer-s9.md#web-ui-and-live-data-feeds)

### Pools: fallback and Stratum V2

An optional fallback pool stays connected alongside the primary. Mining
moves to the fallback after the primary has had no work for 30 s and
moves back after the primary has been stable for 2 minutes. Pools can
also use native Stratum V2 over its encrypted Noise connection, with an
optional pool authority key that defeats man-in-the-middle attacks.

- Fallback: [`failover.rs`](../mujina-miner/src/job_source/failover.rs)
- Stratum V2: [`stratum_v2/`](../mujina-miner/src/stratum_v2/) and
  [`job_source/stratum_v2.rs`][sv2-source]

[sv2-source]: ../mujina-miner/src/job_source/stratum_v2.rs

### Running without Braiins OS

The live runs used a stand-alone OpenWrt-based microSD image with its
own U-Boot, so Braiins OS does not need to be installed. The repository
has the pieces that are specific to the S9:

- a U-Boot patch and config that make the boot loader start from the
  S9's onboard NAND, plus an emulator that checks a NAND boot without
  hardware
  ([`contrib/antminer-s9/u-boot/`](../contrib/antminer-s9/u-boot/));
- an installer that copies a verified SD setup onto NAND with backup,
  read-back checks and a rollback path. It was run once on the live
  NAND of the tested S9i, and the unit then booted and mined from NAND
  ([`install-nand.sh`](../contrib/antminer-s9/install-nand.sh));
- a tool that keeps an SD card's MAC address across re-flashes
  ([`pin-mac.sh`](../contrib/antminer-s9/pin-mac.sh));
- an init script, an example settings file and an NTP fix for kernels
  without namespace support
  ([`contrib/antminer-s9/`](../contrib/antminer-s9/)).

### Diagnostics

- Per-chip counters at `GET /api/v0/boards/antminer-s9/chips`.
- `MUJINA_S9_PROBE_ONLY=1` enumerates the chips without hashing.
- `MUJINA_S9_DUMP_PIC_CAL=1` reads the factory calibration from each
  voltage controller, strictly read-only.

## How it was tested

- **Unit tests.** The port adds about 225 test functions. They cover the
  BM1387 encodings against known-good captures, the work and nonce
  checks, the thermal and fan state machines, the autotuner on
  simulated chains, profile parsing, the power model, the API's input
  validation and security headers, fallback switching, and the Stratum
  V2 client against a mock pool.
- **Script tests.** `install-nand.test.sh`, `pin-mac.test.sh` and
  `sysntpd.test.sh` run the helper scripts against mock tools in
  temporary directories, without touching real NAND or a real miner.
- **Boot loader emulation.** `zynq-spl-nand-emu.py` runs the built
  boot loader through a NAND boot to the kernel entry point.
- **Live hardware.** The first hashing tests ran on one hashboard of an
  Antminer S9j, on top of its installed OS. The longest lasted about
  90 seconds: 1.67 TH/s at 250 MHz, 0 hardware errors and 6 shares
  accepted by a live pool. All the runs below were on one Antminer S9i
  with three 63-chip hashboards.
  The Mujina runs booted from microSD, with power measured at the wall
  by a plug-in meter:

| Run | Settings | Result |
|---|---|---|
| 24-hour soak, fixed settings | 450 / 375 / 450 MHz, 8.20 V | 9.149 TH/s, 694.1 W, **75.9 J/TH**; 0 hardware errors, 0 duplicates, 0 rejected shares, no restarts |
| Braiins OS+ on the same unit (informal reference) | Settings not recorded | about 9.1 TH/s, 699 W, about 77 J/TH, from Braiins OS+'s own power estimate, not a wall meter |
| Current autotuner, 7 h 7 min after the snapshot | 463 / 375 / 463 MHz base, 7.95 V | 8.985 TH/s, 668.7 W, **about 74.4 J/TH**; 0 hardware errors, 0 new duplicates, 0 rejected shares |
| Current autotuner, short snapshot 26 minutes after lock | 463 / 375 / 463 MHz base, 7.95 V | 9.39 TH/s (5-minute average), about 669 W, 71.2 J/TH; a lucky window that did not hold |

The Braiins OS+ row is a brief reading of its own estimate, not a
controlled comparison, and nothing here shows that Mujina is more
efficient than Braiins OS+. The 7-hour autotuned figure is interim and
about 2 % better than the untuned 24-hour baseline. A 24-hour soak with
the autotuned profile is running and has not finished, so there is no
tuned 24-hour figure yet. The fixed-settings soak averaged 9.149 TH/s,
about 68 % of the S9i's 13.5 TH/s rating, because the settings favor
efficiency over hashrate. See
[Antminer S9 results](antminer-s9-results.md) for the full tables and
method.

## Known limitations and next steps

- **One machine fully tested.** Every result above was measured on a
  single S9i. An S9j has only hashed briefly on one hashboard, with an
  early build. Plain S9 (batch 6 and later) uses the same control board
  and hashboards and should work, but we have not run one. Next: test
  on more units, including boards with dead chips.
- **No tuned 24-hour result yet.** The interim 7-hour figure is about
  74.4 J/TH, about 2 % better than the untuned baseline. Next: finish
  the 24-hour autotuned soak and publish it next to the untuned
  baseline.
- **The sub-70 J/TH goal is not met.** The chains already sit at the
  lowest voltage the hardware allows, and higher voltages cost more
  power than they return in hashrate.
- **One weak hashboard.** Chain J7 has several weak chips and locked at
  375 MHz against 463 MHz on the other two. Its lock is probably
  conservative: an earlier tuner version ran it cleanly at 400 MHz.
  The saved log starts at the lock, so it does not show why Stage 1
  stopped where it did. The model puts the possible gain at only about
  0.4 J/TH. Next: capture a full boot-to-lock log before changing the
  tuner.
- **7.95 V voltage floor.** The voltage controller takes a one-byte
  setting, and 7.95 V is the lowest value it can encode, so lower
  voltages cannot be tried.
- **Stratum V2 not tested live.** It passes its tests against a mock
  pool but has not mined on a real Stratum V2 pool. Next: run it
  against a public Stratum V2 pool and record share acceptance.
- **The web UI and API have no login.** Anyone who can reach the port
  can change the pool, the fans or the tuning, or reboot the miner.
  The UI listens on localhost by default and has CSRF and DNS-rebinding
  protection, but that is not access control. Next: add an optional
  password or token.
- **Power is estimated.** The S9 cannot measure its own power, so the
  dashboard shows a model calibrated on one unit (within about 0.1 W of
  the wall meter at the autotuner lock). Other units, PSUs and
  temperatures may differ.
- **NAND install proven only once.** On 2026-12-22 the installer wrote
  the live NAND of the tested S9i (Micron on-die-ECC NAND), using a
  separately taken backup and `--skip-backup`. The partitions passed
  readback and the unit booted and mined from NAND. The installer's
  built-in backup, its rollback and restoring the stock firmware have
  only been tested with mocks. Other NAND chips are untested, and there
  is no long soak from NAND. Next: run one full backup, install and
  restore on hardware.
- **Bring-up watches the fans only at the start.** Chains start one at
  a time, and fan speed is not checked again until all chains are up.
  The chips get no work during bring-up, so they produce little heat.
- **A bad pool setting can stop the daemon.** A malformed Stratum V2
  address or authority key edited by hand into the settings file stops
  the daemon before the web UI starts. Pool settings saved from the web
  UI are validated, so this only happens with hand edits.
- **The SD image recipe is not in this repository.** The guide covers
  installing Mujina on a running Braiins OS or on the project's own
  image, but the scripts that build the OpenWrt image (kernel config,
  device tree, FPGA bitstream packaging) are not included yet.
- **Large files.** `autotuner.rs` (about 3,700 lines) and the S9
  `mod.rs` (about 2,700 lines) do too much in one place. Next: split
  the autotuner into its stages and the profile file format, and move
  the S9 monitor loop and configuration parsing into their own modules.
- **Test gaps.** The hardware paths are only checked on real hardware;
  there is no hardware-in-the-loop test and no recorded capture replay
  of a full bring-up. The full test suite also has to be run again on
  the final commit before submission.

For upstreaming into mainline Mujina, the S9 code would also need to be
split into reviewable pieces (BM1387 driver, S9 board, autotuner, web
UI, Stratum V2) and rebased onto the current upstream branch.
