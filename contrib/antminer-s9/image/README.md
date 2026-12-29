# Build the Antminer S9 microSD image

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

This folder builds the bootable Mujina microSD card image for the
Antminer S9 control board (Zynq-7010) from source. `build-image.sh`
creates a base SD image. `package-rc.py` adds the FPGA bitstream and
NAND installation payloads, as described in [`BUILD.md`](../../../BUILD.md).

An image built from this recipe has not been booted on a miner.

**The base image needs an FPGA bitstream.** `build-image.sh`
does not put `system.bit.gz` on the boot partition; `package-rc.py` does.
Without that file,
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
- Debian's `gcc-arm-linux-gnueabihf` (gcc 14.2.0-19, binutils 2.44) for the NAND boot stage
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
3. applies `openwrt/openwrt-tree.patch`, the BusyBox patches in
   `openwrt/patches-busybox/`, the kernel patches in
   `openwrt/patches-linux/`, the U-Boot patch in
   `openwrt/patches-uboot/`, the U-Boot environment
   `openwrt/files-uboot/uEnv-mujina.txt` and `openwrt/openwrt.config`;
4. builds `mujina-minerd` from this checkout for
   `armv7-unknown-linux-musleabihf` and strips it;
5. builds the guard and adds the root filesystem files in `rootfs/`, plus
   `../pin-mac.sh`, `../install-nand.sh` and the boot partition files in `boot/`;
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

The image appends zeros after the root filesystem to clear the beginning
of any old saved overlay. For a complete reset of a reused card, overwrite
the whole card before writing the image. The SD system does not read saved
settings from NAND.

## Check the image

```sh
sh contrib/antminer-s9/image/verify-image.sh /path/outside/repo/build/mujina-s9-sdcard.img
```

It checks the partition table, the boot files, that no bitstream is
included, the kernel version, the device tree, the root filesystem
files and the login and web UI defaults. For a complete packaged image,
run the same command with sudo and put `--with-nand` before the image path.
Sudo is needed to read protected files such as `/etc/shadow`.

## Defaults and warnings

- The miner gets its address by DHCP. The hostname is `mujina-s9`.
- **Default login.** See [Security](#security) for the security warning.
  Log in with `ssh root@mujina-s9` or on the serial console as `root`.
  Optionally, copy your SSH public key to `authorized_keys` at the top of
  the SD card's FAT boot partition before first boot. The miner imports valid
  Ed25519, RSA (2048 bits or more) and ECDSA keys and ignores invalid ones.
  On every boot, the miner adds valid SD keys to
  `/etc/dropbear/authorized_keys` and keeps all existing keys, including those
  added later over SSH. To remove a key, edit the miner's
  `/etc/dropbear/authorized_keys`, not the SD file. Deleting it only from SD does
  not revoke it; remove it from SD as well so that the next boot does not add it again.
  See [BUILD.md](../../../BUILD.md#first-access).
- **No firewall.** The image runs no firewall. Never forward port 22 or 80 to the internet, and never put the miner on a guest, public or shared network.
- **Web UI and API have no login.** By default the web UI, JSON feed and
  metrics listen on `0.0.0.0:80`. To keep them local-only, set
  `MUJINA_API_LISTEN=127.0.0.1:80` in `/boot/mujina.env` and run
  `/etc/init.d/mujina-minerd restart`. Anyone who can reach the port can
  change the pool, fans, voltage and tuning, or reboot the miner.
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
| `build-image.sh` | Builds the base image. | GPL-3.0-or-later |
| `package-components.py` | Installs rebuilt BusyBox and kernel modules and removes USB packages. | GPL-3.0-or-later |
| `package-rc.py` | Adds the FPGA bitstream and NAND payloads to a base image. | GPL-3.0-or-later |
| `verify-image.sh` | Checks a built image. | GPL-3.0-or-later |
| `openwrt/openwrt.config` | OpenWrt `.config` for the S9 image. | GPL-2.0-only |
| `openwrt/openwrt-tree.patch` | Changes to OpenWrt's zynq U-Boot package, kernel config and image recipe. | GPL-2.0-only |
| `openwrt/patches-busybox/` | Debian backports for BusyBox CVE-2026-38752 through CVE-2026-38755. | GPL-2.0-only |
| `openwrt/patches-linux/0010-dts-antminer-s9-mujina-fpga.patch` | S9 device tree: FPGA UIO devices, GPIO, I2C, NAND. | GPL-2.0-only |
| `openwrt/patches-linux/0011-gpio-xilinx-optional-fixed-base.patch` | Linux Xilinx GPIO driver: optional fixed GPIO base. | GPL-2.0-only |
| `openwrt/patches-linux/0012-mtd-micron-pl35x-nand.patch` | Linux Micron NAND: on-die ECC and raw writes. | GPL-2.0-only |
| `openwrt/patches-uboot/130-antminer-s9-512mb-ram.patch` | U-Boot device tree: declare the real 512 MiB of RAM. | GPL-2.0-only |
| `openwrt/files-uboot/uEnv-mujina.txt` | U-Boot environment: FPGA clocks, bitstream load, kernel command line. | GPL-2.0-only |
| `boot/README.txt`, `boot/mujina.env` | Files placed on the boot partition. | GPL-3.0-or-later |
| `rootfs/` | Files placed in the root filesystem. | GPL-3.0-or-later, except files adapted from OpenWrt, listed in [`NOTICE`](../../../NOTICE) |

Pinned versions: OpenWrt `b46cd5b9d451a27891431e1f0dbfa0abb2313943`
(r39455), Linux 6.18.67 (SHA-256
`5101aecb9198c8153f6915b5f5186333b8e5f01b7f19ae465f39c14dc3a0a54c`),
U-Boot 2026.04 (SHA-256
`ac7c04b8b7004923b00a4e5d6699c5df4d21233bac9fda690d8cfbc209fff2fd`).
OpenWrt checks the kernel and U-Boot hashes when it downloads them.
