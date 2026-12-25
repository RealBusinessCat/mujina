# Antminer S9 results

Mujina running on the original Antminer S9 control board, driving all
three BM1387 hashboards (189 chips), with fan, voltage and temperature
control. This page collects the measured results behind the Antminer S9
support described in [antminer-s9.md](antminer-s9.md).

All results below come from one live-tested Antminer S9i (13.5T) with
three 63-chip hashboards, powered by one power supply. Other units and
power supplies will differ.

## Summary

- **Runs without Braiins OS installed.** Mujina boots from its own
  OpenWrt-based microSD image with Linux 6.18 (kernel 6.18.67) and its
  own U-Boot configuration. The FPGA bitstream it loads is still the
  `s9io` 1.0.2 bitstream from Braiins OS 22.08.1 (build `0x5FCA47E9`);
  see [Requirements](antminer-s9.md#requirements). The scripts that
  build the SD image are in
  [`contrib/antminer-s9/image/`](../contrib/antminer-s9/image/README.md);
  they do not build a NAND image and do not include the FPGA bitstream,
  which the image needs before the miner program can start. This
  project's own SD image is not
  published, and an image built from that recipe has not been booted
  on a miner.
  `contrib/antminer-s9/pin-mac.sh` keeps an SD card's Ethernet MAC
  address across re-flashes, and `contrib/antminer-s9/install-nand.sh`
  installs a verified SD setup onto the onboard NAND flash. It backs
  up every flash partition first and checks what it writes by reading it
  back; its backup and restore have been tested with mocks only (see
  below).
- **NAND install.** On 2026-12-22, `install-nand.sh` was run three times
  on the live NAND of the tested S9i, which has Micron on-die-ECC NAND,
  each time with `--skip-backup`, relying on one backup of the original
  Braiins flash taken beforehand. The first run, with an earlier version
  of the installer, hit an erase I/O error on one partition and reported
  large ECC-failed counts, yet still reported OK. The third run was
  clean: all five written partitions passed readback verification. The
  unit then booted from NAND and mined for 57 minutes (725 shares submitted, 0
  hardware errors, while autotuning). All three runs used versions of
  the installer older than the one in this repository. The current
  version adds stricter erase and ECC checks, a full backup and a second
  confirmation, and has been tested with mocks only, not on a miner. A
  cold
  power-cycle boot from NAND is unproven. The installer's built-in
  backup and restoring the stock firmware have only been tested with
  mocks. There is no automatic rollback. Our backup of the original Braiins
  flash was read by a kernel set to 1-bit ECC instead of the chip's 4-bit
  on-die ECC, which probably explains why it reports many uncorrectable reads,
  and it may not restore exactly. The install guide checks the ECC mode before
  the backup. Other NAND chips are untested, and there is no long soak from
  NAND.
- **Efficiency.** At 450 / 375 / 450 MHz (chains J6 / J7 / J8) and
  8.20 V, Mujina measured about **75.8-76.0 J/TH** at the wall, drawing
  about **694-699 W**, with die temperatures around **65 °C** on the
  warmest chain. For reference only, a brief reading of Braiins OS+
  22.02.4-plus on the same machine, taken from Braiins OS+'s own power
  estimate rather than a wall meter, showed about **77 J/TH** at about
  699 W. That is not a controlled comparison, and these results do not
  show that Mujina is more efficient than Braiins OS+.
- **Stability.** Over the completed 24-hour SD soak (23 h 58 m of
  uptime): **0 duplicate nonces**, **0 hardware errors**, 0 ERROR log
  lines, 0 work FIFO stalls, 0 pool reject lines, and a single miner
  process with no restarts. The only pool event was one brief pool
  timeout at 11:48 AM ET on 2026-12-22: the miner reconnected in the
  same second, a share was accepted about 10 seconds later, and all
  three chains kept hashing throughout. The 24-hour realized hashrate
  was **9.149 TH/s** at **694.1 W** average wall power, or
  **75.9 J/TH** (see [24-hour soak test](#24-hour-soak-test)).
- **Autotuner.** The current two-stage autotuner locked all three
  chains at 7.95 V. Over the next 7.28 h, the locked tune (build
  `f40c4b1`) averaged **8.987 TH/s** at **668.7 W** average wall power,
  or about **74.4 J/TH**, about 2 % better than the untuned 75.9 J/TH
  (see [Autotuner after the lock](#autotuner-after-the-lock)). The fan
  target (65 °C untuned, 70 °C tuned; about 5 W, roughly 0.5 of the
  1.5 J/TH) and the build also changed, so the tuner does not get
  credit for the whole difference, and the tuned run is shorter. This is
  an interim figure from build `f40c4b1`, and 14 weak chips held that
  run's hashrate about 4 % below what its clocks should give. The
  24-hour soak with the same saved profile on the final build
  (`c6507db`) measured **9.358 TH/s** at **670.6 W** average wall power,
  or **71.66 J/TH** (see [Untuned vs.
  autotuned](#untuned-vs-autotuned-24-hour-comparison)). A dashboard
  5-minute reading shortly after the lock showed 71.2 J/TH; that is
  the dashboard's older share-based five-minute estimate, and nonce
  counts over about the same five minutes give 9.04 TH/s and about
  74.0 J/TH. A five-minute window is too short to judge efficiency.

## Measurement methodology

- **Hashrate (nonce rate).** Each chip reports nonces at the chip
  difficulty of 64 (`chip_difficulty=64`, ticket mask `0xfc`). The
  realized hashrate over a window is
  `delta(valid_nonces) x 64 x 2^32 / dt`, with `dt` taken from
  `/proc/uptime` or the chip-snapshot timestamps. Short windows
  (about one minute) scatter by a few percent, so the soak table also
  lists the average since the previous checkpoint (about 3 hours), which
  is the steadier figure.
- **Separate error accounting.** `valid_nonces` counts only nonces
  that pass software verification and match the chip target.
  Duplicates (a chip reporting the same nonce again for the same work)
  are counted in `duplicates` and are not counted as valid. Nonces
  that fail verification are counted in `hw_errors`. Nonces whose
  hash reached difficulty 1 but not the chip ticket difficulty are
  counted in `below_target`; a rising `below_target` on a chain or
  chip indicates a brownout. Counting duplicates or below-target nonces
  as valid would inflate the reported hashrate.
- **Wall power.** Power is measured at the wall with a smart-plug power
  meter, so it includes the PSU and fans. Efficiency (J/TH) is wall
  watts divided by the nonce-rate hashrate. The plug reports to Home
  Assistant about every 37 s; the meter's model and accuracy are not
  recorded here. Averages over a run are time-weighted unless noted.

## Efficiency comparison

Same Antminer S9i. The Mujina rows are wall-metered. The Braiins OS+
row is a brief reading from Braiins OS+'s own power estimate, not a
wall-meter reading, so it is not comparable like for like.

| Firmware | Settings | W | TH/s | J/TH |
|---|---|---:|---:|---:|
| Braiins OS+ 22.02.4-plus (informal reference) | Settings not recorded, own estimate | ~699 | ~9.1 | ~77 |
| Mujina, before the work FIFO fix | 450 / 375 / 450 MHz, 8.20 V | 676-679 | ~7.8 (nonce rate) | ~87 |
| Mujina, pre-soak benchmark | 450 / 375 / 450 MHz, 8.20 V | 698.7 | 9.197 (nonce rate) | 76.0 |
| Mujina, soak start (T=0) | 450 / 375 / 450 MHz, 8.20 V | 698.1 | 9.198 (nonce rate) | 75.9 |
| Mujina, soak checkpoint 7 (~21 h) | 450 / 375 / 450 MHz, 8.20 V | 694.2 | 9.161 (nonce rate since checkpoint 6) | 75.8 |
| Mujina, 24-hour soak (final) | 450 / 375 / 450 MHz, 8.20 V | 694.1 (24 h average) | 9.149 (nonce rate over 24 h) | 75.9 |

Before the work FIFO fix, about 12% of the nonces the chips reported
were duplicates caused by work starvation in the FPGA work FIFO, and the
realized hashrate was about 7.8 TH/s. After the fix, duplicates dropped
to 0 and the realized hashrate rose to about 9.2 TH/s, close to the
9.15 TH/s nominal for these clocks. Wall power rose from about 676-679 W
to about 699 W because the chips now hash continuously.

## Tuning findings

Empirical results from per-chain and per-chip sweeps on the same unit.
Treat them as a starting point for your own unit. See
[Tuning takeaways](antminer-s9.md#tuning-takeaways) for the procedure.

| Setting | Wall W | Nonce-rate TH/s | Nonce-rate J/TH | Notes |
|---|---:|---:|---:|---|
| 450 MHz / 8.30 V uniform | 731.9 | 8.41 | 87.0 | Baseline before the work FIFO fix. |
| 450 MHz / 8.20 V uniform | 682.6 | 6.62 | 103.1 | Chain J7 browned out (`below_target` 4,120). |
| 450 MHz / 8.20 V, J7 chips 14 and 25 at 375 MHz | 669.0 | 6.37 | 105.0 | Per-chip fix: brownout moved to another J7 chip. |
| 450 MHz / 8.20 V, J7 at 375 MHz | 678.8 | 7.95 | 85.4 | Chain-level fix: J7 recovered (`below_target` 0). Repeat: 87.3 J/TH. |
| 450 MHz / 8.20 V, J7 at 375 MHz, after the work FIFO fix | 698.7 | 9.197 | 76.0 | Current soak settings. |

Why chain-level tuning beat per-chip tuning on this unit:

- A chain's chips share one voltage set by the chain's PIC voltage
  controller, so a chain that is short of voltage browns out as a whole.
  At 8.20 V / 450 MHz, chain J7 collapsed while J6 and J8 stayed
  healthy.
- Per-chip `below_target` counts locate brownouts well, but the chips
  that browned out first were not the chips with the lowest
  `valid_nonces` at nominal voltage.
- Slowing only the two J7 chips that flagged `below_target` moved the
  brownout to another chip and lowered J7's output. Slowing the chips
  with the lowest baseline `valid_nonces` changed nothing measurable,
  and raising the strongest J7 chips lowered J7's output.
- Lowering the whole J7 chain to 375 MHz recovered it
  (`below_target` back to 0). The 8.20 V profile with J7 slowed used
  about 53 W less than the 8.30 V baseline at similar efficiency.
- Per-chip frequency overrides pace work for the fastest chip on the
  chain, so they are not a free way to slow individual chips.

## 24-hour soak test

Cold boot from the SD image on 2026-12-21 at about 12:27 PM ET, at 450 /
375 / 450 MHz (J6 / J7 / J8) and 8.20 V. Read-only checkpoints about
every 3 hours, with the final checkpoint at 12:24-12:26 PM ET on
2026-12-22. The same miner process ran throughout. The build was commit
`d62a1b3`, with fixed settings, a Stratum V1 pool and SD boot. The
autotuner, Stratum V2, the fallback pool, the web UI and NAND boot were
not part of this soak.

| Checkpoint | Elapsed | Nonce-rate TH/s (checkpoint window) | Nonce-rate TH/s (since previous checkpoint) | Wall W | J/TH (since previous checkpoint) | Duplicates | hw_errors | below_target (cumulative) | Stale (cumulative) | Die °C J6 / J7 / J8 |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| T=0 | 0 h | 9.198 | - | 698.1 | 75.9 (T=0 window) | 0 | 0 | 1 | 0 | 65.6 / 55.8 / 63.7 |
| 1 | ~2 h 58 m | 8.981 | 9.162 (since stable hashing) | 693.1 | ~75.6 | 0 | 0 | 4 | 0 | 65.13 / 55.81 / 63.94 |
| 2 | ~5 h 57 m | 9.498 | 9.140 | 693.5 | 73.0 (checkpoint window) | 0 | 0 | 11 | 4 | 64.69 / 55.81 / 64.19 |
| 3 | ~8 h 56 m | 9.115 | 9.141 | 693.0 | 75.8 | 0 | 0 | 20 | 37 | 64.69 / 56.13 / 63.75 |
| 4 | ~12 h 0 m | 8.727 | 9.125 | 694.1 | 76.1 | 0 | 0 | 28 | 47 | 65.25 / 56.31 / 64.13 |
| 5 | ~15 h 0 m | 9.299 | 9.151 | 693.4 | 75.8 | 0 | 0 | 32 | 47 | 64.75 / 55.81 / 64.69 |
| 6 | ~17 h 57 m | 9.179 | 9.142 | 693.0 | 75.8 | 0 | 0 | 37 | 67 | 65.13 / 56.25 / 64.56 |
| 7 | ~21 h 0 m | 9.046 | 9.161 | 694.2 | 75.8 | 0 | 0 | 42 | 82 | 65.25 / 56.25 / 63.56 |
| 8 (final) | ~23 h 58 m | 8.999 | 9.176 | 693.9 | 75.6 | 0 | 0 | 48 | 93 | 64.75 / 55.31 / 63.56 |

Notes:

- The checkpoint-window figures are about one-minute samples and scatter
  on both sides of the long-run average (8.727 to 9.498 TH/s). The
  since-previous-checkpoint averages stayed between 9.125 and
  9.176 TH/s.
- `below_target` and stale counters rose slowly in isolated steps,
  with no accompanying WARN/ERROR lines and 0 pool reject lines.
- The hottest die since boot was 69.75 °C, during warmup. After warmup
  the warmest chain stayed around 64-66 °C.
- Checkpoint 2 recorded efficiency only for its short checkpoint window
  (73.0 J/TH at 9.498 TH/s) and for the API average (76.6 J/TH).
- Checkpoint 8's efficiency is for the window since checkpoint 7
  (693.9 W / 9.176 TH/s).

### Final 24-hour results

Final checkpoint on 2026-12-22 at 12:24-12:26 PM ET, about 23 h 58 m
after the cold boot. The same miner process (PID unchanged) ran for the
whole soak, and all three chains (189/189 chips) were hashing at the
end. All 8,627 board-status samples since boot showed 3 running chains
and no fault.

| Metric | 24-hour result |
|---|---|
| Uptime | 23 h 58 m |
| Realized nonce-rate hashrate (24 h) | **9.149 TH/s** (J6 3.229 / J7 2.694 / J8 3.226) |
| API hashrate (average at final checkpoint) | **9.184 TH/s** |
| Lowest ~5-minute window since stable hashing | 8.814 TH/s |
| Average wall power (24 h, time-weighted) | **694.1 W** (never above 750 W after warmup) |
| Efficiency (wall, 24 h nonce rate) | **75.9 J/TH** |
| Duplicates | **0** (all 189 chips) |
| hw_errors | **0** |
| below_target (cumulative) | 48 (J6 18 / J7 11 / J8 19) |
| Stale (cumulative) | 93 |
| Pool rejects | **0** |
| Shares submitted | 22,473 |
| Hottest die since boot | 69.75 °C (during warmup) |
| Final die temperatures J6 / J7 / J8 | 64.75 / 55.31 / 63.56 °C |
| Fans | 2,640 / 2,520 RPM at 84% PWM |
| Restarts | 0 |
| Pool events | 1 brief pool timeout at 11:48 AM ET; reconnected in the same second, first share accepted about 10 s later, no chain interruption |

## Autotuner after the lock

The two-stage autotuner (see
[Two-stage autotuner](antminer-s9.md#two-stage-autotuner)) ran on the
same S9i after a reboot, in `auto` mode with the `efficiency`
objective. It locked all three chains about 75 minutes after boot, at
7.95 V with base frequencies of 463 / 375 / 463 MHz (J6 / J7 / J8) and
20 strong chips nudged up to 475-499 MHz.

### Interim 7.28-hour result

The table compares a `/api/v1/feed` snapshot taken 26 minutes after the
lock with one taken 7.28 h later, with the same locked tune running
throughout.

| Metric | Interim result |
|---|---|
| Build | `f40c4b1`, booted from microSD |
| Fan target | 70 °C (the untuned 24-hour soak used 65 °C) |
| Interval | 7.28 h |
| Nonce-rate hashrate over the interval | **8.987 TH/s** |
| Average wall power over the interval (wall meter, time-weighted) | **668.7 W** |
| Efficiency (wall, nonce rate) | about **74.4 J/TH** |
| Hardware errors | 0 |
| New duplicates | 0 (the 498 counted during tuning stayed unchanged) |
| Shares | 6,485 more accepted, 0 rejected |

This is an interim figure from 7.28 hours on build `f40c4b1`. The
24-hour result with the saved autotuned profile on the final build is
in [Untuned vs. autotuned](#untuned-vs-autotuned-24-hour-comparison).
Compared with the untuned 24-hour baseline of 75.9 J/TH, it is about
2 % better. The tuner does not get credit for the whole difference: the
fan target changed from 65 °C to 70 °C (about 5 W, roughly 0.5 of the
1.5 J/TH), and the build changed too. The tuned run is also shorter
(7.28 h against 24 h). Its hashrate was held down by 14 weak chips
(see the notes below), which cost about 4 %. With those chips at their
board's median, the run works out to about 9.36 TH/s, and the same
profile measured 9.358 TH/s over 24 hours on the final build, about
2.3 % above the untuned 9.149 TH/s. Wall power over the interval stayed
between 667.5 and 669.8 W.

### Short snapshot after the lock

The `/api/v1/feed` snapshot taken 26 minutes after the lock is kept
here for reference. Nonce counts over about five minutes around the
snapshot give 9.04 TH/s and about 74.0 J/TH. Its 5-minute averages are
the dashboard's older share-based five-minute estimate, from a build
before the dashboard measured hashrate from verified nonces. A
five-minute window is too short to judge efficiency; the 7.28-hour
average above is the better guide.

| Metric | Snapshot, 26 minutes after the lock |
|---|---|
| Hashrate, live | 9.213 TH/s |
| Hashrate, 5-minute average (dashboard, older share-based estimate) | 9.39 TH/s |
| Hashrate, nonce count over about the same 5 minutes | 9.04 TH/s (about 74.0 J/TH at 669 W) |
| Power | 669.2 W estimated by the power model; the wall meter read about the same (669.1 W) |
| Efficiency, live | 72.6 J/TH |
| Efficiency, 5-minute average (dashboard, older share-based estimate) | 71.2 J/TH |
| Shares since boot | 1,587 submitted, 1,587 accepted, 0 rejected, 0 stale |
| Die temperature J6 / J7 / J8 | 69.5 / 59.3 / 70.1 °C |
| Fans | 2,220 RPM at 70 % |

In the build measured here, the live per-chain hashrates in the feed
were not per-chain measurements: the feed split the measured total
hashrate between the chains in proportion to their clock speeds. Later
builds measure each chain from its own verified nonces.

Notes:

- Chain J7 locked at 375 MHz, 88 MHz below the other two. It has several
  weak chips (two of them return only about 26 % and 31 % of the chain's
  median nonce count). Its Stage 2 result scored worse than its Stage 1
  point, so the final guard reverted the chain to 7.95 V / 375 MHz. The
  J7 locked at 375 MHz because it scored 74.07 J/TH against 74.27 for
  388 MHz when both were compared at the same moment; the difference is
  within measurement noise. The power model puts
  the possible gain from a faster J7 at only about 0.4 J/TH.
- The 498 duplicates are nonces a chip reported twice for the same work.
  They are dropped in the miner and never reach the pool. All of them
  were counted during tuning; none were counted after the lock.
- 7.95 V is the lowest setting Mujina allows (the voltage controller's
  one-byte range ends about 10 mV lower), so the tuner cannot test
  lower voltages on this hardware. 7.95 V ran on one miner through the
  24-hour autotuned soak with no hardware errors and no restarts.
- Weak chips: during the tuned run, 14 chips produced well below
  normal. After a 62 s wall power cut and 27 minutes at 8.20 V, 13 of
  them were at 96-106 % of their board's median, so they had most
  likely stopped at the lower voltage. J8 chip 60 (57 %) and J7 chip 43
  (55 %) are low even at 8.20 V. This is one miner and one run.
- Known issue (2026-12-23): with build `f40c4b1`, starting straight at
  the saved 7.95 V left boards slow every time it was tried. The new
  code starts the boards at 8.20 V and steps down to the saved voltage,
  and ramps each board's clock up at every start. On the final build,
  nine start-up tests all passed with no board restart (see
  [Nine start-up tests on the final
  build](#nine-start-up-tests-on-the-final-build)). The start-up ramp is
  a precaution, not a proven cure, and the cause of the slow boards is
  still unproven. In our earlier test, a stuck board needed the miner
  turned off at the wall for about a minute and a start at 8.20 V.

## Nine start-up tests on the final build

On 2026-12-23 the final build (`c6507db`) with the saved autotuned
profile (463 / 375 / 463 MHz base, 7.95 V) was started nine times on
the same S9i with the same power supply: three cold starts from power
off, three service restarts and three reboots. The pass limits were: the
miner reaches 95 % of the tuned hashrate (8.54 TH/s) and every board
reaches its saved 7.95 V and saved clock within 10 minutes of the
program start; the 30-minute hold that follows averages at least
8.54 TH/s with no return to 8.20 V; and each board averages at least
90 % of its tuned rate. "Time to 95 %" is the time from the program
start recorded in the miner's log until the first feed sample whose
reported rig hashrate is at least 8.54 TH/s. Timing from the feed
samples' own clock instead gives 82-88 s, because that clock puts the
program start about 2-4 s later; both are far inside the 10-minute
limit. Hold averages are counted from nonces, weighted
by the chip difficulty in force, not taken from dashboard readings.

| Start | Type | Time to 95 % (8.54 TH/s), from the log's program start | Boards at 7.95 V | Board restarts | 30-minute hold, TH/s | Mean wall W |
|---|---|---:|---|---:|---:|---:|
| 1 | cold | 89 s | 8 min 23 s | 0 | 9.330 | 670.2 |
| 2 | service restart | 86 s | 8 min 15 s | 0 | 9.304 | 671.0 |
| 3 | reboot | 90 s | 8 min 21 s | 0 | 9.376 | 670.8 |
| 4 | cold | 86 s | 8 min 15 s | 0 | 9.394 | 671.1 |
| 5 | service restart | 90 s | 8 min 15 s | 0 | 9.406 | 672.3 |
| 6 | reboot | 84 s | 8 min 23 s (J7 at 8 min 07 s) | 0 | 9.409 (hold of 32 min 47 s, see below) | 672.07 |
| 7 | cold | 87 s | 8 min 16 s | 0 | 9.375 | 670.6 |
| 8 | service restart | 90 s | 8 min 16 s | 0 | 9.433 | 670.5 |
| 9 | reboot | 88 s | 8 min 14 s | 0 | 9.404 | 670.4 |

All nine starts passed, and 0 of the 9 needed a board restart. Across
the nine, 95 % was reached in 84-90 s, every board reached 7.95 V
between 8 min 07 s and 8 min 23 s, and the holds averaged
9.304-9.433 TH/s. No board ended above 7.95 V or returned to 8.20 V
during a hold. No shares were rejected. Hardware errors: 1 on J7 in
start 1 and 1 on J6 in start 7, none in the other starts.

Start 6 has a gap in the feed samples. The computer that recorded the
feed samples restarted, and no feed samples survive from 8:21:53 to
8:42:29 PM ET, 20 min 36 s inside start 6's hold. The miner was not
touched and kept running the same program. For that stretch the hold is
checked by the miner's own continuous log (no board restart and no
voltage change after 7.95 V), its nonce and share counters, and the
stored history of the plug meter (readings between 670.8 and 674.2 W),
not by feed samples. Start 6's hold is therefore measured over
32 min 47 s instead of 30 minutes. One earlier boot was cut short by a
fault in the test script, not by the miner, and is not counted.

These tests show that the final build starts reliably on this one S9i
with this one power supply. The clock ramp at each board start is a
precaution, not a proven cure, and the cause of the slow boards seen
with build `f40c4b1` is still unproven.

## Untuned vs. autotuned (24-hour comparison)

The untuned column is the completed 24-hour fixed-setting soak above
(450 / 375 / 450 MHz, 8.20 V). The autotuned column is for the 24-hour
soak with the profile from the
[autotuner after the lock](#autotuner-after-the-lock) section, on the
same S9i and power supply, on the final build (`c6507db`). It ran from
10:48:31 PM ET on 2026-12-23 to 10:48:31 PM ET on 2026-12-24, on the
same program run that began with the ninth start-up test. The program
and the saved tuning profile were unchanged from the start to the end.

| Metric (24 h) | Untuned baseline | Autotuned (chain, then chip) |
|---|---|---|
| Build | `d62a1b3`, fixed settings | `c6507db`, saved autotuned profile |
| Settings | 450 / 375 / 450 MHz, 8.20 V | 463 / 375 / 463 MHz base, 7.95 V, 70 °C fan target |
| Duration | 23 h 58 m | 24 h 00 m |
| Nonce-rate TH/s (24 h realized) | 9.149 (API average 9.184) | 9.358 (J6 3.342, J7 2.688, J8 3.328) |
| Wall W | 694.1 (24 h average) | 670.6 (24 h average; 668.0-675.6) |
| J/TH (wall, nonce rate) | 75.9 | 71.66 |
| Shares submitted | 22,473 | 23,038, all accepted |
| Duplicates | 0 | 2 (both on J8) |
| hw_errors | 0 | 0 |
| below_target (cumulative) | 48 | 52 added during the 24 h (J6 14, J7 14, J8 24) |
| Stale (cumulative) | 93 | 0 |
| Pool rejects | 0 | 0 |
| Hottest die since boot | 69.75 °C (during warmup); ~64-66 °C after warmup | 70.69 °C (J6), highest in the 24 h; J6 69.4-70.7, J7 58.6-60.2, J8 68.6-69.6 °C |
| Restarts | 0 | 0 |
| Pool events | 1 brief pool timeout, reconnected in the same second, no chain interruption | none; the miner stayed on the primary pool |

Both columns are from one S9i with one power supply. The autotuned
hashrate is counted from valid nonces over the exact 24 hours. The
share count is the pool counter from the first to the last sample
inside the same 24 hours. A later check,
24 h 24 min after the start, showed 23,417 shares submitted and
23,417 accepted, with 0 rejected and 0 stale. All three boards ran in
every sample, the voltage never went above 7.95 V, and no chip fell
below 80 % of its board's median nonce count (the lowest was J8 chip 3
at 0.937). That chip ran about 6 % slow through the whole run and
returned both duplicates, at 11:32 AM and 4:03 PM ET on 2026-12-24.
None were counted after that.

The autotuned column is lower in J/TH than the untuned baseline, but
the tuner does not get credit for the whole difference: the build and
the fan target (65 °C untuned, 70 °C tuned) also changed between the
two runs. Nothing in this comparison shows that Mujina is more
efficient than Braiins OS+.
