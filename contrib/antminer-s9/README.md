# Antminer S9 helper files

| File | Purpose |
|------|---------|
| `mujina-minerd.init` | OpenWrt/BusyBox init script, installed as `/etc/init.d/mujina-minerd`. |
| `mujina-minerd.init.test.sh` | Off-target tests for the init script (config path default, accepted pool URL schemes): `sh contrib/antminer-s9/mujina-minerd.init.test.sh`. |
| `mujina-minerd.env.example` | Example configuration, installed as `/etc/mujina-minerd.env`. Every setting is commented out except `MUJINA_S9_ENABLE`, `MUJINA_USB_DISABLE`, `RUST_LOG` and `MUJINA_STOP_BOSMINER`. |
| `pin-mac.sh` | Deployer tool (run on your computer) that keeps an SD card's Ethernet MAC address when the card is re-flashed. |
| `pin-mac.test.sh` | Tests for `pin-mac.sh`: `sh contrib/antminer-s9/pin-mac.test.sh`. |
| `install-nand.sh` | Permanent microSD-to-NAND installer (run on the miner while booted from microSD). |
| `install-nand.test.sh` | Off-rig mock test suite for `install-nand.sh`: `sh contrib/antminer-s9/install-nand.test.sh`. |
| `u-boot/` | U-Boot v2026.04 patch, Kconfig fragment and notes for the microSD + NAND boot loader (`boot.bin`, `u-boot.img`). |
| `openwrt-files/etc/init.d/sysntpd` | OpenWrt `sysntpd` init script for the S9 rootfs overlay, installed as `/etc/init.d/sysntpd`. It only runs `ntpd` inside a `ujail` sandbox when the kernel has PID namespaces, so `ntpd` still starts (and the clock syncs) on kernels built without namespace support. |
| `sysntpd.test.sh` | Off-target tests for the `sysntpd` overlay: `sh contrib/antminer-s9/sysntpd.test.sh`. |
| `tools/zynq-spl-nand-emu.py` | Off-rig emulator that runs `boot.bin` + `u-boot.img` through a NAND boot to the kernel entry. |
| `image/` | Builds the bootable microSD card image from source (SD image only, not a NAND image). See [`image/README.md`](image/README.md). |

See [docs/antminer-s9.md](../../docs/antminer-s9.md) for installation,
[the configuration reference](../../docs/antminer-s9.md#configuration-reference),
[keeping a MAC address across re-flashes](../../docs/antminer-s9.md#sd-card-mac-address),
and [permanent NAND installation](../../docs/antminer-s9.md#permanent-nand-installation).
