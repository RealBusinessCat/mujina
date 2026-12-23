# Supported Antminer S9 hardware

This document describes which Antminer S9-family models and control
boards are supported by Mujina's Antminer S9 driver, which variants are
unsupported (and refused safely), and how to identify your hardware
before booting an SD image.

## Compatibility matrix

| Model | Control board / SoC | Hashboards and ASICs | Voltage control | Status |
| --- | --- | --- | --- | --- |
| **Antminer S9i** (stock rating 13–14.5 TH/s) | Xilinx Zynq-7010 (XC7Z010, 512 MiB RAM) | 3 × 63 BM1387 (189 chips) | PIC16F1704 per board (fw `0x03`) | **Live-tested** |
| **Antminer S9 (batch 6+)** (stock rating 10–14 TH/s) | Xilinx Zynq-7010 (XC7Z010, 512 MiB RAM) | 3 × 63 BM1387 (189 chips) | PIC16F1704 per board (fw `0x03`) | **Target (inferred)** |
| **Antminer S9j** (stock rating 14–14.5 TH/s) | Xilinx Zynq-7010 (XC7Z010, 512 MiB RAM) | 3 × 63 BM1387 (189 chips) | PIC16F1704 per board (fw `0x03`) | **Target (one hashboard, brief test)** |
| Antminer S9 (batches 1–5, early "C5") | Non-Xilinx ("C5" / BeagleBone daughter board) | 3 × 63 BM1387 | Unregulated / no PIC | **Unsupported** |
| Antminer S9k (stock rating 13.5–14 TH/s) | Ctrl_C43 (Zynq XC7Z007S) | 3 × 60 BM1393 (180 chips) | Different PIC + EEPROM | **Unsupported** |
| Antminer S9 SE (stock rating 16–17 TH/s) | Ctrl_C43 (Zynq XC7Z007S) | 3 × 60 BM1393 (180 chips) | Different PIC + EEPROM | **Unsupported** |
| Antminer S9 Hydro (stock rating 18.5 TH/s) | Zynq (Hydro layout) | 4 × 54 BM1387 (216 chips) | T9+-style dsPIC + EEPROM | **Unsupported** |
| Antminer T9 | Zynq / C5 | 57 BM1387 per chain | Different PIC voltage formula | **Unsupported** |
| Antminer T9+ | Zynq | 18 BM1387 × 3 chains (54/board) | dsPIC33 + AT24C02 EEPROM | **Unsupported** |

> **Testing status:** the Antminer **S9i** is live-tested on real
> hardware (one unit). **S9 (batch 6+)** and **S9j** share the same
> Xilinx Zynq-7010 control board, 63-chip BM1387 hashboards, and
> PIC16F1704 (`0x03`) voltage controller design, so support is inferred
> from the shared architecture. An early build hashed on one hashboard
> of one S9j in one short test of up to about 90 seconds, recorded only
> in notes made at the time; no log was kept. No full three-board run
> has been done on an S9j, and nothing has been run on a plain S9.

## How to identify your hardware

1. **Control board (Zynq-7010 vs C5 vs Ctrl_C43):**
   - **Supported Zynq-7010 (S9 batch 6+, S9i, S9j):** Single-piece
     Xilinx Zynq-7010 board with 512 MiB DDR3, three hashboard
     connectors used on **J6, J7, J8**, and boot-mode jumper **JP4**
     next to the microSD slot (move JP4 to SD to boot from microSD
     without touching NAND).
   - **Unsupported early "C5" (S9 batches 1–5):** Non-Xilinx control
     board; the Zynq SD image will not boot. Early hashboards without a
     PIC voltage controller are refused (`no PIC answered`).
   - **Unsupported Ctrl_C43 (S9k, S9 SE):** Uses an XC7Z007S FPGA and
     60-chip BM1393 hashboards; not compatible with the Zynq-7010
     bitstream or BM1387 driver.

2. **Hashboard layout guard (63 BM1387 chips):**
   - Mujina checks the `s9io` FPGA version, verifies PIC firmware `0x03`
     (never reflashing the PIC), checks chip ID `0x1387`, and requires
     **exactly 63 BM1387 chips** per chain.
   - Non-63-chip boards (S9k/S9 SE with 60, S9 Hydro/T9+ with 54, T9
     with 57) and boards with dead chips are refused with an
     `unsupported hashboard layout` error.
   - For **repair boards** with fewer than 63 working BM1387 chips, set
     `MUJINA_S9_ALLOW_PARTIAL_CHAIN=1` to opt in explicitly.

## Temperature sensors and NCT218

Mujina probes the I2C master inside the last BM1387 chips — standard
chips `61` and `62` first, then falling back across `58..=62` — at 8-bit
I2C addresses `0x98`, `0x9a`, and `0x9c`:

- **TMP451** (TI, `0x55`): PCB + ASIC die channels.
- **TMP421/422/423** (TI, `0x55` / `0x21..=0x23`): PCB + ASIC die
  channels.
- **ADT7461** (ADI, `0x41`): PCB + ASIC die channels.
- **NCT218** (Nuvoton, `0x1a`): PCB channel only. Mujina logs a warning
  and applies an estimated die temperature (`PCB + 15 °C`) so
  closed-loop fan control and the 85 °C die / 75 °C PCB thermal cutoffs
  continue to protect the board.

If no known sensor answers, Mujina logs any unknown SMBus ID encountered
and refuses to hash without thermal protection.

## Fans and single-fan conversions

- Stock S9/S9i/S9j units ship with two 12 V PWM fans with tachometer
  feedback. Mujina defaults to `MUJINA_S9_MIN_FANS=2` and refuses to
  power hashboards if fewer than `MUJINA_S9_MIN_FANS` fans report
  non-zero RPM.
- **Single-fan conversions** (for example, quiet space-heater builds
  with one fan connected): set `MUJINA_S9_MIN_FANS=1`.
- Fans without a working tachometer wire read `0 RPM` and are not
  counted as spinning. If an active fan channel drops to `0 RPM` while
  PWM is active, Mujina logs a warning and trips the fan-failure
  shutdown if spinning fans fall below `MUJINA_S9_MIN_FANS`.

## Read-only PIC flash diagnostics

Set `MUJINA_S9_DUMP_PIC_CAL=1` to perform a **strictly read-only**
startup dump of factory calibration sections from each hashboard's
PIC16F1704 flash (bad-core counts, factory frequency index table,
optional backup voltage / test-OK temperature, and temperature offset
bytes). Mujina never writes, erases, or reflashes PIC flash.
