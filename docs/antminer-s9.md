# Antminer S9 (experimental)

Mujina can drive the hashboards of an Antminer S9 from its own control
board (Xilinx Zynq-7010, 32-bit ARMv7). Support is at an early stage:
the daemon brings chains up far enough to enumerate their BM1387 chips
and then holds them idle. Hashing is not implemented yet.

## Requirements

- A Linux image on the control board that loads an s9io FPGA bitstream
  and exposes its register windows as UIO devices named
  `chainN-common`, `chainN-cmd-rx`, `chainN-work-rx`, `chainN-work-tx`
  and `fan-control`, plus `/dev/i2c-0` and the sysfs GPIO interface.
  Braiins OS provides all of these.
- A static ARMv7 musl build of `mujina-minerd`:

  ```sh
  cargo build --release --target armv7-unknown-linux-musleabihf --bin mujina-minerd
  ```

  This needs an `armv7l-linux-musleabihf` cross toolchain for the C
  parts of the dependency tree, for example:

  ```sh
  export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=armv7l-linux-musleabihf-gcc
  export CC_armv7_unknown_linux_musleabihf=armv7l-linux-musleabihf-gcc
  ```

## Hardware interfaces

| Function             | Interface                                            |
|----------------------|------------------------------------------------------|
| Chip commands, work  | s9io core per connector JN, UIO `chainN-*` windows    |
| Fans                 | `fan-control` UIO window: RPS x4 at 0x00, PWM at 0x10 |
| Hashboard voltage    | PIC16F1704 on `/dev/i2c-0`, address 0x50 + N - 1       |
| Hashboard reset      | sysfs GPIO 888 + N - 1 (low = reset)                 |
| Hashboard present    | sysfs GPIO 897 + N - 1 (high = present)              |

The S9 uses connectors J6, J7 and J8. Register maps and protocol details
follow Braiins' GPL-3.0-or-later open-source S9 work (the
`zynq-io-am1-s9` FPGA design and the `bosminer-am1-s9` driver).

## Bring-up sequence (probe mode)

1. Set the fan duty cycle and wait until enough fans report RPM.
2. For each requested connector with a board present: reset the s9io
   core, check its version, set 115740 baud, and hold the chips in reset.
3. Reset the PIC, start its application, and check its firmware version
   (0x03). Program the voltage, enable the DC-DC converter, and start a
   1 s heartbeat.
4. Power-cycle the chips, release reset, and broadcast a read of the
   chip address register. Retry until 63 BM1387 chips answer.
5. Send `CHAIN_INACTIVE` and assign addresses 0, 4, ..., 248, then read
   them back to verify.
6. Keep the chains powered for `MUJINA_S9_PROBE_HOLD_SECS`, then turn the
   DC-DC converters off. The daemon keeps running until it is stopped.

## Safety

- No hashboard is powered unless `MUJINA_S9_MIN_FANS` fans spin.
- Every powered board is supervised: on shutdown (SIGINT/SIGTERM), on
  any bring-up error, and on drop, the DC-DC converter is disabled. If the
  process dies without cleanup, the PIC cuts power about 10 s after the
  last heartbeat.
- On exit the fans are left at 100 %.
- Voltage is limited to 8.0-9.2 V. A PIC with unknown firmware is left
  unpowered; the PIC is never reflashed.

Stop any other miner process that uses the FPGA, the fans, or the PICs
before starting Mujina, and stay with the machine during first power-up.

## Configuration

```sh
MUJINA_S9_ENABLE=1 MUJINA_S9_CHAINS=7 MUJINA_USB_DISABLE=1 ./mujina-minerd
```

See `mujina-minerd --help` for every `MUJINA_S9_*` variable.
