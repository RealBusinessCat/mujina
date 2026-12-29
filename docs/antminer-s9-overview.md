# Mujina on the Antminer S9: overview

## Security

**SECURITY WARNING: By default this image accepts logins as root with the password "root" on the console and over SSH, and its web UI and API listen on your whole local network (port 80) with no login. Anyone who can reach this miner on your network can take full control of it, change its pool and payout settings, and change voltage, frequency and fan settings, which can damage the hardware. Use it only on a network you trust, never expose it to the internet, change the root password right away with `passwd`, and see [Make the web UI local-only](#make-the-web-ui-local-only) to make the web UI and API local-only. Provided under GPL-3.0-or-later with NO WARRANTY.**

### Change the root password

Log in on the serial console or with `ssh root@<miner-ip>`, run `passwd`,
and enter the new password twice.

### Make the web UI local-only

The image listens on all network interfaces, `MUJINA_API_LISTEN=0.0.0.0:80`,
by default. To keep the web UI and API on the miner only, edit
`/boot/mujina.env` on the miner and add the following line, replacing any
existing `MUJINA_API_LISTEN` line:

```sh
MUJINA_API_LISTEN=127.0.0.1:80
```

Restart the miner service to apply the change:

```sh
/etc/init.d/mujina-minerd restart
```

You can also add the same line to `mujina.env` on the SD card's FAT boot
partition from a computer before booting. To open the web UI to the network
again, set `MUJINA_API_LISTEN=0.0.0.0:80` or remove that line, then restart
the service.

This page explains, in plain language, what the Antminer S9 port of
Mujina does, how each part works, how it was tested and what is still
missing. It is written for challenge reviewers and for anyone who wants
to run or build on the port. Step-by-step instructions are in the
[Antminer S9 guide](antminer-s9.md); the measurements are in
[Antminer S9 results](antminer-s9-results.md).

This is an unofficial port in the RealBusinessCat/mujina fork, not a
256 Foundation release, and it comes with no warranty. It can damage
hardware or leave NAND unbootable: read "Read this first" at the top of
the [Antminer S9 guide](antminer-s9.md) before running anything.

## Contents

- [Glossary for first-time owners](#glossary-for-first-time-owners)
- [What it is and why it matters](#what-it-is-and-why-it-matters)
- [Status at a glance](#status-at-a-glance)
- [What works](#what-works)
- [How it was tested](#how-it-was-tested)
- [Known limitations and next steps](#known-limitations-and-next-steps)

## Glossary for first-time owners

Short explanations of words used on this page and in the
[Antminer S9 guide](antminer-s9.md) and
[Antminer S9 results](antminer-s9-results.md).

- **Hashboard (chain).** One of the three boards inside the miner that
  hold the mining chips. The S9's three hashboard connectors are called
  J6, J7 and J8. Each board has 63 BM1387 chips.
- **Hashrate (TH/s).** How many hashes the miner computes per second, in
  trillions (terahashes). Higher is faster.
- **Nonce.** A result a chip reports when it finds a hash that meets a
  set target. This port checks every nonce in software before counting
  it, and the hashrate figures here are counted from those checked
  nonces.
- **Share.** A nonce good enough to send to the pool as proof of work.
  The pool accepts or rejects each share.
- **Rejected share.** A share the pool did not accept. 0 is best.
- **Hardware error (hw_errors).** A nonce that failed the software
  check, often a sign of chips running too fast for their voltage or
  getting too hot.
- **Duplicate.** A nonce a chip reported twice for the same work. It is
  dropped and never sent to the pool.
- **Wall power (W).** The power the whole miner draws from the outlet,
  including the power supply and fans, measured here with a plug-in
  meter.
- **Efficiency (J/TH).** Joules of energy per trillion hashes, here
  wall watts divided by hashrate. Lower is better.
- **Autotuner.** The part of Mujina that tries voltage and clock
  settings on its own, keeps the efficient ones, saves them and reuses
  them on later starts. When it has finished it is **locked**.
- **Soak.** A long test run, here 24 hours, used to check stability.
- **SD card and NAND.** The miner can boot from a microSD card, or from
  the NAND flash chip built into its control board.
- **Stratum V1 and Stratum V2.** The protocols miners use to talk to a
  pool. V1 is the older, widely used one; V2 is newer and encrypted.
- **Fallback pool.** A second pool that takes over if the main
  (primary) pool stops working.

## What it is and why it matters

The Antminer S9 is one of the best-known Bitcoin miners of the last
decade, and it ships with closed firmware. This port lets Mujina, the
256 Foundation's open-source mining firmware, run directly on the S9's
own control board (a Xilinx Zynq-7010 with a 32-bit ARM CPU) and drive
all three stock hashboards (3 x 63 = 189 BM1387 chips).

No hardware has to be changed, and no chip or voltage controller
firmware is rewritten: Mujina talks to the existing FPGA design, the
hashboard voltage controllers, the fans and the temperature sensors
through standard Linux interfaces. Mujina's own code stays readable
and changeable, with no developer fee; the FPGA bitstream is still a
Braiins binary (see below). An open-source port also keeps old
machines useful, and the S9 is the proof case for running Mujina on
older hardware.

## Status at a glance

All results are from one Antminer S9i with one power supply.

| Area | Status |
|---|---|
| Hashing on all three hashboards | Works. Every nonce is checked in software before it counts. |
| Stability with fixed settings | A 24-hour soak finished with 0 hardware errors, 0 rejected shares and no restarts. |
| Efficiency with fixed settings | 75.9 J/TH measured at the wall over 24 hours (9.149 TH/s, 694.1 W). |
| Efficiency with the autotuner | 71.66 J/TH measured at the wall over a 24-hour soak (9.358 TH/s, 670.6 W), on build `c6507db` with the saved autotuned profile. |
| Start-up on the final build | Nine start-up tests passed, and none of the nine needed a board restart. |
| Fan, heat and power safety | Works. The cutoff and fan logic are covered by unit tests. |
| Status web page, JSON feed, Prometheus metrics | Working. There is no login. |
| Stratum V1 pools | Works on live pools. |
| Fallback pool | Works. The logic that switches pools is covered by unit tests. |
| Stratum V2 | Built and tested against a mock pool; not yet run against a live pool. |
| Booting without Braiins OS (SD card or NAND) | The measured runs booted from an SD card. Earlier versions of the NAND installer were run three times on the live S9i, which then booted and mined from NAND for 57 minutes. The current installer, including its backup and restore, has been tested with mock tools only. |
| Hardware coverage | One Antminer S9i fully tested. One short test on one hashboard of an S9j, known only from notes made at the time, with no log kept. The plain S9 (batch 6 and later) is expected to work but has not been tested. |

## What works

Each item below says what the feature does, how it works, and where the
code lives. Paths are relative to the repository root.

### Driving the S9 control board

The FPGA bitstream used in all tests is the `s9io` 1.0.2 build from
Braiins OS 22.08.1 (build `0x5FCA47E9`). Braiins has published source
only for an earlier version of this design (`s9io` 0.2), and this
repository does not include the bitstream. It exposes one serial engine
per hashboard connector, plus a fan controller, as memory-mapped
register windows. Linux makes each window available as a UIO device,
which Mujina maps and reads and writes directly. The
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

1. **Stage 1** lowers each board's voltage in 50 mV steps (Efficiency
   mode, the default) down to the 7.95 V floor, then raises the clock in
   12.5 MHz steps at the lowest clean voltages. Every candidate is scored by the modeled wall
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
cannot add extra lines to the settings file. Each chain's hashrate on
the dashboard and in the feed is measured from that chain's own
verified nonces over the last minute; the total is their sum, and the
rolling averages, the efficiency figures and the best efficiency since
boot (a one-hour average) use the same verified nonces.

The dashboard also has an **On** / **Off** switch in each hashboard
row, in connector order (J6, J7, J8), which takes effect at the next
start. It shows the best efficiency since boot, a one-hour average that
starts empty at every program start, and the energy used since
boot with its estimated cost. The cost uses a power price you can save,
and until you do it uses a US average of 0.18 dollars per kWh: the US
residential average for the 12 months ending October 2026, from the
EIA Electric Power Monthly, Table 5.3. A fallback pool row shows a
fallback that is saved for the next start as well as one that is
loaded.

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

An optional fallback pool stays connected alongside the primary.
Mining moves to the fallback once the primary has had no work for 30 s,
and moves back after the primary has been stable for 2 minutes. A
disconnect starts the 30 s at once. If the primary stays connected but
stops sending work, the miner first drops that connection, after 2
minutes on Stratum V1 or 5 minutes on Stratum V2, and the 30 s starts
then. Pools can also use native Stratum V2 over its encrypted Noise
connection, with an optional pool authority key that protects against
man-in-the-middle attacks.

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
- an installer that copies a verified SD setup onto NAND. It backs up
  every flash partition first and checks what it writes by reading it
  back; its backup and restore have been tested with mocks only, and
  it has no automatic rollback (see
  [Known limitations](#known-limitations-and-next-steps)). Earlier
  versions were run three times on the live NAND of the tested S9i, and
  the unit then booted and mined from NAND for 57 minutes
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
  Antminer S9j, on top of its installed OS. This was one short test,
  recorded only in notes made at the time; no log was kept. The notes
  say the longest run lasted about 90 seconds: 1.67 TH/s at 250 MHz,
  0 hardware errors and 6 shares accepted by a live pool. All the runs
  below were on one Antminer S9i
  with three 63-chip hashboards.
  The Mujina runs booted from microSD, with power measured at the wall
  by a plug-in meter, except the short snapshot row, where the power
  model's 669.2 W and the meter's 669.1 W agreed to 0.1 W:

| Run | Settings | Result |
|---|---|---|
| 24-hour soak, fixed settings | 450 / 375 / 450 MHz, 8.20 V | 9.149 TH/s, 694.1 W, **75.9 J/TH**; 0 hardware errors, 0 duplicates, 0 rejected shares, no restarts |
| Braiins OS+ on the same unit (informal reference) | Settings not recorded | about 9.1 TH/s, 699 W, about 77 J/TH, from Braiins OS+'s own power estimate, not a wall meter |
| Current autotuner, 7.28 h after the snapshot (build `f40c4b1`) | 463 / 375 / 463 MHz base, 7.95 V, 70 °C fan target | 8.987 TH/s, 668.7 W (wall meter), **about 74.4 J/TH**; 0 hardware errors, 0 new duplicates, 0 rejected shares |
| 24-hour soak, autotuned profile (build `c6507db`) | 463 / 375 / 463 MHz base, 7.95 V, 70 °C fan target | 9.358 TH/s, 670.6 W (wall meter), **71.66 J/TH**; 0 hardware errors, 2 duplicates, 0 rejected shares, no restarts |
| Current autotuner, short snapshot 26 minutes after lock (build `f40c4b1`) | 463 / 375 / 463 MHz base, 7.95 V | nonce counts over about 5 minutes: 9.04 TH/s, about 74.0 J/TH. The dashboard's older share-based 5-minute estimate read 9.39 TH/s, 71.2 J/TH. A 5-minute window is too short to judge efficiency; use the 7.28-hour row |

The Braiins OS+ row is a brief reading of its own estimate, not a
controlled comparison, and nothing here shows that Mujina is more
efficient than Braiins OS+. The 24-hour autotuned soak measured
71.66 J/TH, against 75.9 J/TH for the untuned 24-hour baseline. The
tuner does not get credit for the whole difference: the fan target also
changed, from 65 °C in the untuned run to 70 °C in the tuned run, and
the build changed too. The 7.28-hour row is an earlier interim figure
from build `f40c4b1`.
The short snapshot row is a 5-minute window and is not an efficiency
result. All figures in the table are from one S9i with one power
supply.

### Nine start-up tests on the final build

On 2026-12-23 the final build (`c6507db`) with the saved autotuned
profile (463 / 375 / 463 MHz base, 7.95 V) was started nine times on the
same S9i: three cold starts from power off, three service restarts and
three reboots. All nine passed. None of the nine needed a board
restart. Each start reached 95 % of the tuned hashrate (8.54 TH/s)
84-90 s after the program started, measured from the program start in
the miner's log, and every board reached its saved
7.95 V between 8 min 07 s and 8 min 23 s after the program started. The
30-minute holds that followed averaged 9.304-9.433 TH/s, counted from
nonces.

One start, start 6 (a reboot), has no feed samples from 8:21:53 to
8:42:29 PM ET, 20 min 36 s inside its hold, because the computer
recording the samples restarted. For that stretch the hold is checked
by the miner's own log, its nonce and share counters and the stored
history of the plug meter, not by feed samples, and the hold is
measured over 32 min 47 s instead of 30 minutes. One earlier boot was
cut short by a fault in the test script, not by the miner, and is not
counted.

The clock ramp at each board start is a precaution, not a proven cure.
The cause of the slow boards seen earlier is still unproven.

The fixed-settings soak averaged 9.149 TH/s,
about 68 % of the S9i's 13.5 TH/s rating, because the settings favor
efficiency over hashrate. See
[Antminer S9 results](antminer-s9-results.md) for the full tables and
method.

## Known limitations and next steps

- **One machine fully tested.** Every result above was measured on a
  single S9i. One short test hashed on one hashboard of an S9j with an
  early build, recorded only in notes made at the time; no log was
  kept. Plain S9 (batch 6 and later) uses the same control board
  and hashboards and should work, but we have not run one. Next: test
  on more units, including boards with dead chips.
- **Tuned 24-hour result.** The 24-hour soak with the saved autotuned
  profile measured 71.66 J/TH (9.358 TH/s, 670.6 W), against
  75.9 J/TH for the untuned baseline. Part of that difference comes
  from the fan target and the build, which also changed between the two
  runs, so the tuner does not get credit for the whole difference. See
  [the results](antminer-s9-results.md#untuned-vs-autotuned-24-hour-comparison).
- **Efficiency is still above 70 J/TH.** The chains already sit at the
  lowest voltage the hardware allows, and higher voltages cost more
  power than they return in hashrate.
- **One weak hashboard.** Chain J7 has several weak chips and locked at
  375 MHz against 463 MHz on the other two. J7 locked at 375 MHz
  because it scored 74.07 J/TH against 74.27 for 388 MHz when both were
  compared at the same moment; the difference is within measurement
  noise. The model puts the possible gain from a faster J7 at only
  about 0.4 J/TH.
- **7.95 V voltage floor.** 7.95 V is the lowest setting Mujina allows
  (the voltage controller's one-byte range ends about 10 mV lower), so
  lower voltages cannot be tried. 7.95 V ran on one miner through the
  24-hour autotuned soak with no hardware errors and no restarts.
- **Known issue: the API pause does not pause mining.** Sending
  `PATCH /miner` with `{"paused": true}` succeeds and the status
  then says "Mining is paused", but the hashboards keep hashing. They
  stay powered and hot, so never treat a "paused" miner as safe to
  touch: switch it off at the wall first. The dashboard has no pause
  button, so this affects API users only. To stop mining, stop the
  service or switch the miner off. Next: make the API refuse the
  request with a clear "not supported" error, or make it really pause.
- **Known issue: slow boards after a start at the saved voltage
  (2026-12-23).** With build `f40c4b1`, starting straight at the saved
  7.95 V left boards slow every time it was tried. The new code starts
  the boards at 8.20 V and steps down to the saved voltage, and ramps
  each board's clock up at every start. On the final build, nine
  start-up tests on the same S9i all passed with no board restart (see
  [Nine start-up tests on the final
  build](#nine-start-up-tests-on-the-final-build)). The start-up ramp is
  a precaution, not a proven cure, and the cause of the slow boards is
  still unproven. In our earlier test, a stuck board needed the miner
  turned off at the wall for about a minute and a start at 8.20 V.
- **Stratum V2 not tested live.** It passes its tests against a mock
  pool but has not mined on a real Stratum V2 pool. Next: run it
  against a public Stratum V2 pool and record share acceptance.
- **The web UI and API have no login.** Anyone who can reach the port
  can change the pool, the fans or the tuning, or reboot the miner.
  The S9 image serves the UI on all network interfaces (port 80) by default.
  It has CSRF and DNS-rebinding
  protection, but that is not access control. Next: add an optional
  password or token.
- **Power is estimated.** The S9 cannot measure its own power, so the
  dashboard shows a model calibrated on one unit (within about
  0.1 W of the wall meter at the start and at the end of the interim
  autotuned run). Other units, PSUs and
  temperatures may differ.
- **NAND install tested on one unit.** On 2026-12-22 the installer was
  run three times on the live NAND of the tested S9i (Micron on-die-ECC
  NAND), each time with `--skip-backup`, relying on one backup of the
  original Braiins flash taken beforehand. The first run, with an
  earlier version of the installer, hit an erase I/O error on one
  partition and reported large ECC-failed counts, yet still reported OK.
  The third run was clean. The miner then booted and mined from NAND for
  57 minutes (725 shares submitted, 0 hardware errors, while
  autotuning). All
  three runs used versions of the installer older than the one in this
  repository. The current version adds stricter erase and ECC checks, a
  full backup and a second confirmation, and has been tested with mocks
  only, not on a miner. A cold power-cycle boot from NAND
  is unproven. The installer's own backup and restore have only been
  tested with mock tools, and it has no automatic rollback. Our backup of the
  original Braiins flash was read by a kernel set to 1-bit ECC instead of the
  chip's 4-bit on-die ECC, which probably explains why it reports many
  uncorrectable reads, and it may not restore exactly. The install guide
  checks the ECC mode before the backup. Other NAND chips are untested, and
  there is no long soak from NAND. Next: run one full backup, install and
  restore on hardware.
- **Bring-up watches the fans only at the start.** Chains start one at
  a time, and fan speed is not checked again until all chains are up.
  The chips get no work during bring-up, so they produce little heat.
- **The project's own SD image is not published.** No SD card image
  from this project is offered for download. The scripts that build
  the project's OpenWrt microSD image (kernel config, device tree and
  the boot files) are in
  [`contrib/antminer-s9/image/`](../contrib/antminer-s9/image/README.md).
  They do not build a NAND image, and they do not include the FPGA
  bitstream, which the image needs before the miner program can start.
  An image built from that recipe has
  not been booted on a miner.
- Planned: replace the Braiins OS bitstream with one built from Braiins' open-source BM13xx v1.0 design (GPL-3.0-or-later, 2020), with our changes. It will also contain AMD/Xilinx standard IP blocks, which are not open source. Once it works on a miner, publish a ready-to-flash image. Later: write our own FPGA design.
- **Large files.** `autotuner.rs` (about 3,700 lines) and the S9
  `mod.rs` (about 2,700 lines) do too much in one place. Next: split
  the autotuner into its stages and the profile file format, and move
  the S9 monitor loop and configuration parsing into their own modules.
  Split `autotuner.rs` into smaller modules, each with its own tests.
- **Test gaps.** The hardware paths are only checked on real hardware;
  there is no hardware-in-the-loop test and no recorded capture replay
  of a full bring-up.

For upstreaming into mainline Mujina, the S9 code would also need to be
split into reviewable pieces (BM1387 driver, S9 board, autotuner, web
UI, Stratum V2) and rebased onto the current upstream branch.
