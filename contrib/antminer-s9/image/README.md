# Build the Antminer S9 microSD image

This folder builds the bootable Mujina microSD card image for the
Antminer S9 control board (Zynq-7010) from source. It covers the SD
card image only. It does not build a NAND image; the NAND installer in
[`../install-nand.sh`](../install-nand.sh) is a separate tool, and the
payloads it writes to NAND are not built here.

An image built from this recipe has not been booted on a miner.

**The image needs an FPGA bitstream that is not included.** The build
does not put `system.bit.gz` on the boot partition. Without that file,
U-Boot cannot program the FPGA, and the miner program does not start.
An image built here is therefore not a mining image on its own.
If you have the bitstream, copy it to the root of the boot partition
under the exact name `system.bit.gz`.

## Requirements

A Linux build host with the packages OpenWrt needs to build from source
(see [OpenWrt's build system
installation](https://openwrt.org/docs/guide-developer/toolchain/install-buildsystem)),
plus:

- `git`, `patch`, `unzip`
- `mtools`, `dosfstools` (`mkfs.fat`)
- for `verify-image.sh`: `squashfs-tools`, `device-tree-compiler`,
  `u-boot-tools`
- Rust with the `armv7-unknown-linux-musleabihf` target, and an
  `armv7l-linux-musleabihf` cross toolchain for the C parts of the
  dependency tree (see
  [Building from source](../../../docs/antminer-s9.md#building-from-source))

Allow about 25 GB of disk space for the build folder.

## Build

From the root of this repository:

```sh
sh contrib/antminer-s9/image/build-image.sh --work /path/outside/repo/build
```

The script:

1. checks that the needed tools are installed;
2. takes OpenWrt commit `b46cd5b9d451a27891431e1f0dbfa0abb2313943`
   (r39455) from a fresh clone, or from `--openwrt DIR`, and exports a
   clean tree into the work folder;
3. applies `openwrt/openwrt-tree.patch`, the kernel patches in
   `openwrt/patches-linux/`, the U-Boot patch in
   `openwrt/patches-uboot/`, the U-Boot environment
   `openwrt/files-uboot/uEnv-mujina.txt` and `openwrt/openwrt.config`;
4. builds `mujina-minerd` from this checkout for
   `armv7-unknown-linux-musleabihf` and strips it;
5. adds the root filesystem files in `rootfs/`, plus `../pin-mac.sh`,
   and the boot partition files in `boot/`;
6. builds OpenWrt and writes the uncompressed image.

Options: `--work DIR`, `--openwrt DIR`, `--jobs N`, `--out FILE`, `--force`, `--allow-dirty`.
`--out` must not already exist unless `--force` is given. The script refuses to run as root, and refuses uncommitted changes unless `--allow-dirty` is given.
The work folder must be outside the repository. OpenWrt downloads are
kept in `DIR/dl` and checked by hash by OpenWrt when reused.

## Write the card

Write the image with a tool that shows the device's size and name (for
example Raspberry Pi Imager or balenaEtcher). If you use `dd`, run
`lsblk` before and after inserting the card and check the size; writing
to the wrong disk destroys its data. Never write to the disk your
system runs from.

## Check the image

```sh
sh contrib/antminer-s9/image/verify-image.sh /path/outside/repo/build/mujina-s9-sdcard.img
```

It checks the partition table, the boot files, that no bitstream is
included, the kernel version, the device tree, the root filesystem
files and the login and web UI defaults.

## Defaults and warnings

- The miner gets its address by DHCP. The hostname is `mujina-s9`.
- **Default root password: change it first.** On first boot the image turns on SSH password login for root on all network interfaces, with the published default password `mujina`. Anyone who can reach the miner can log in as root with it. Connect the miner only to a trusted wired network, log in, and run `passwd` before anything else. Adding a key to `authorized_keys` on the boot partition does **not** turn password login off; once your key works, turn it off with `uci set dropbear.@dropbear[0].PasswordAuth='off'; uci set dropbear.@dropbear[0].RootPasswordAuth='off'; uci commit dropbear; /etc/init.d/dropbear restart`.
  - After adding your key to `authorized_keys`, reboot the miner (the key is copied in at boot).
  - Before turning password login off, keep your current SSH session open and check in a second terminal that `ssh -o PasswordAuthentication=no root@mujina-s9` logs in with the key.
  - If you lock yourself out, power the miner off, correct `authorized_keys` on the card's boot partition from a computer, and boot again.
  - Flashing the image again may not reset the password or the login settings: the image file ends before the area of the card that holds saved settings. For a full reset, copy `mujina.env` and `mac-address.txt` off the card, overwrite the whole card with zeros (a quick format is not enough), then flash it. That brings back the default password and password login. A different image can also bring back the default password, and old SSH keys may remain, so check both after every flash.
  - These steps match the image's files and settings but have not yet been run on a miner.
- **No firewall.** The image runs no firewall. Never forward port 22 or 80 to the internet, and never put the miner on a guest, public or shared network.
- **Web UI and API have no login.** The web UI, JSON feed and metrics listen on all interfaces, port 80 (`0.0.0.0:80`), over plain HTTP. Anyone who can reach the port can, without a password, change the pool (and so who gets paid), the fans, voltage and tuning, or reboot the miner, and pool settings travel unencrypted. Use it only on a network you trust. Set `MUJINA_API_LISTEN=127.0.0.1:80` in `mujina.env` to limit it to the miner itself (then set the pool in `mujina.env`).
- No pool is set. The miner stays idle until a pool is saved.
- The MAC address is not fixed. On first boot the miner creates
  `mac-address.txt` on the boot partition with a random locally
  administered address and reuses it later. [`../pin-mac.sh`](../pin-mac.sh)
  keeps it across re-flashes.

## License

The scripts and configuration in this directory are by RealBusinessCat
and Mujina contributors. Patches to OpenWrt, Linux and U-Boot are
licensed GPL-2.0-only, matching the projects they change. Our own
scripts are licensed GPL-3.0-or-later. Linux is GPL-2.0-only; OpenWrt is
GPL-2.0-only; U-Boot is GPL-2.0 or later. The table below lists each file's license.

## Credits

Built on OpenWrt (commit b46cd5b9d451), Linux 6.18 and U-Boot, including
OpenWrt's Antminer S9 support. The device tree's FPGA addresses follow
Braiins' public Linux device tree (braiins/linux-xlnx). Parts of the
Mujina S9 driver are adapted from Braiins Systems s.r.o.'s
GPL-3.0-or-later code.

## No affiliation

This is an unofficial project. It is not affiliated with or endorsed by
the 256 Foundation, Bitmain, Braiins or OpenWrt. Antminer is a trademark
of Bitmain. Braiins and Braiins OS are trademarks of Braiins.

## Your own risk

This software comes with no warranty. Running it can damage hardware,
void warranties, cause electrical or fire hazards, or leave the miner
unbootable.

## Files

| File | Purpose | Licence |
|------|---------|---------|
| `build-image.sh` | Builds the image. | GPL-3.0-or-later |
| `verify-image.sh` | Checks a built image. | GPL-3.0-or-later |
| `openwrt/openwrt.config` | OpenWrt `.config` for the S9 image. | GPL-2.0-only |
| `openwrt/openwrt-tree.patch` | Changes to OpenWrt's zynq U-Boot package, kernel config and image recipe. | GPL-2.0-only |
| `openwrt/patches-linux/0010-dts-antminer-s9-mujina-fpga.patch` | S9 device tree: FPGA UIO devices, GPIO, I2C, NAND disabled. | GPL-2.0-only |
| `openwrt/patches-linux/0011-gpio-xilinx-optional-fixed-base.patch` | Linux Xilinx GPIO driver: optional fixed GPIO base. | GPL-2.0-only |
| `openwrt/patches-uboot/130-antminer-s9-512mb-ram.patch` | U-Boot device tree: declare the real 512 MiB of RAM. | GPL-2.0-only |
| `openwrt/files-uboot/uEnv-mujina.txt` | U-Boot environment: FPGA clocks, bitstream load, kernel command line. | GPL-2.0-only |
| `boot/README.txt`, `boot/mujina.env` | Files placed on the boot partition. | GPL-3.0-or-later |
| `rootfs/` | Files placed in the root filesystem. | GPL-3.0-or-later, except `etc/init.d/sysntpd` (GPL-2.0-only, from OpenWrt) |

Pinned versions: OpenWrt `b46cd5b9d451a27891431e1f0dbfa0abb2313943`
(r39455), Linux 6.18.67 (SHA-256
`5101aecb9198c8153f6915b5f5186333b8e5f01b7f19ae465f39c14dc3a0a54c`),
U-Boot 2026.04 (SHA-256
`ac7c04b8b7004923b00a4e5d6699c5df4d21233bac9fda690d8cfbc209fff2fd`).
OpenWrt checks the kernel and U-Boot hashes when it downloads them.
