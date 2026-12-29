# U-Boot for Antminer S9 microSD + NAND boot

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

## SSH remote forwarding

Dropbear (the SSH server) runs with `-j` and `-k` on SD and NAND boots, in normal and failsafe mode, which turns off local and remote port forwarding. This mitigates CVE-2026-159627 (medium severity; needs an authenticated login). No upstream fix was available when this was released.

The Antminer S9 kernel has Multipath TCP, IPv4 and IPv6 multicast routing, IPsec/XFRM and USB support disabled. USB devices, including USB sticks, do not work with this image. Use the microSD card or onboard NAND to install or restore the image, and the onboard Ethernet port for networking.

Files for building the U-Boot SPL (`boot.bin`) and U-Boot (`u-boot.img`)
that `install-nand.sh` writes to NAND `mtd0` and `mtd1`.

| File | Purpose |
|------|---------|
| `antminer-s9-nand-boot.patch` | Full delta against U-Boot v2026.04 (OpenWrt's `120-antminer-s9-restore-sdboot-capability.patch` plus the NAND boot changes below). Apply with `patch -p1`. The patched U-Boot files are GPL-2.0 or GPL-2.0-or-later; see the note at the top of the patch. |
| `nand-boot.config` | Kconfig fragment to apply on top of `bitmain_antminer_s9_defconfig`. |
| `../tools/zynq-spl-nand-emu.py` | Off-rig emulator that runs `boot.bin` + `u-boot.img` through a NAND boot without hardware. |

## Build

`build-image.sh` runs `build-nand-uboot.sh`, which performs these steps with
`SOURCE_DATE_EPOCH=1797441308`, `TZ=UTC`, an empty `.scmversion` and Debian's
`arm-linux-gnueabihf` gcc 14.2.0-19 with binutils 2.44 (the compiler of the
hardware-tested NAND boot stage). It stops if the resolved `.config` differs from
`nand-boot.full.config` or the outputs differ from `nand-boot.sha256`:

```sh
sh contrib/antminer-s9/u-boot/build-nand-uboot.sh u-boot-2026.04.tar.bz2 OUTDIR WORKDIR
```

The equivalent manual steps are:

```sh
cd u-boot-2026.04
patch -p1 < .../contrib/antminer-s9/u-boot/antminer-s9-nand-boot.patch
make O=out ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- bitmain_antminer_s9_defconfig
scripts/kconfig/merge_config.sh -m -O out out/.config .../contrib/antminer-s9/u-boot/nand-boot.config
make O=out ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- olddefconfig
make O=out ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- -j8 spl/boot.bin u-boot.img
```

## What the NAND boot changes do

- `zynq_nand.c` gains `nand_spl_load_image()`, so SPL can load
  `u-boot.img` from NAND `0x100000` when the boot-mode jumper selects
  NAND. SPL needs `CONFIG_SPL_OF_TRANSLATE` to map the controller to
  `0xe1000000`.
- SPL sets `NAND_SKIP_BBTSCAN`. `nand_bbt.c` is not built into SPL, so
  `chip->scan_bbt` stays NULL there. Without this flag, the first
  bad-block check jumps to address 0 and SPL restarts forever: the board
  sits at idle power with no network. SPL uses the per-block bad block
  markers instead.
- The on-die-ECC `read_page` hook returns the OOB when the caller asks
  for it. Before this, U-Boot never found the on-flash BBT that Linux
  writes (its pattern and version live in the OOB), so it erased and
  rewrote the last two NAND blocks on every boot.
- `CONFIG_NAND_ZYNQ_USE_BOOTLOADER1_TIMINGS` is off, so U-Boot programs
  `set_cycles = 0x245A55`. That is the value Bitmain/Braiins NAND SPL
  uses on this board with the SMC clock at 100 MHz.
- The default environment's `nandboot` loads the s9io bitstream from
  `mtd3` and `fit.itb` from `mtd4`, then boots `root=ubi0:rootfs` on
  `mtd5`.

## Off-rig check

```sh
uv run --no-project --with unicorn python contrib/antminer-s9/tools/zynq-spl-nand-emu.py \
  --boot-bin boot.bin --nand 0x0:boot.bin --nand 0x100000:u-boot.img \
  --nand 0x400000:system.bit.gz --nand 0x800000:fit.itb --bbt --stop-at 0x8000
```

A good build prints the SPL and U-Boot banners, the two NAND reads, and
`Starting kernel ...`, then reports `REACHED 0x00008000` with
`NAND program/erase attempts: 0`. The emulator does not model the FPGA
configuration port, so `FPGA load FAILED` is expected there.
