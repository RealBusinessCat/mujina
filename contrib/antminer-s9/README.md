# Antminer S9 helper files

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
| `image/` | Builds the bootable microSD card image and NAND installation payloads from source. See [`image/README.md`](image/README.md). |

See [docs/antminer-s9.md](../../docs/antminer-s9.md) for installation,
[the configuration reference](../../docs/antminer-s9.md#configuration-reference),
[keeping a MAC address across re-flashes](../../docs/antminer-s9.md#sd-card-mac-address),
and [permanent NAND installation](../../docs/antminer-s9.md#permanent-nand-installation).
