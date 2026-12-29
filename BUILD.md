# Build the Mujina S9 SD and NAND image

This release candidate uses the unchanged mujina-s9-fpga Build 4 bitstream
and the frozen mujina-minerd source at
`c6507dbc06d98bd2a5d26f5140210f800da30b75`. The recipe itself can also build
the miner from its own checkout.

## First access

There is no default root password. Root starts locked, and SSH accepts only
public keys, including in failsafe mode. Neither normal boot nor failsafe mode
opens an unauthenticated serial console. Choose either of these two ways to
set up the first login.

### Option 1: put an SSH key on the SD card

1. On your computer, create an SSH key if you do not have one:
   `ssh-keygen -t ed25519`.
2. After writing the image to the SD card, copy your **public** key
   (`~/.ssh/id_ed25519.pub`) to the top of the card's FAT boot partition
   and name the copy `authorized_keys`. Never copy the private key.
   Put one key on each line if you want several keys.
3. Boot the miner and connect with `ssh root@mujina-s9`, or use the
   address shown by your router.

The file `/boot/authorized_keys` is the only SD card key file. The miner
validates each key exactly as the setup page does and imports valid keys
before SSH starts. It then marks setup as done and removes any
`setup-code.txt`, so the setup page does not open. If the setup page is
already open and a valid key is added while the miner is running, the miner
imports it and closes the page. Invalid keys are logged by line number, without
their contents, and ignored. If no valid key remains and there are no other
credentials, the setup page opens.

### Option 2: use the first-boot setup page

1. Write the image, boot the miner, and connect it to a trusted LAN.
2. Read the one-time code on the serial console, or power off and read
   `setup-code.txt` from the SD card's boot partition.
   Each boot without completed setup generates a new code, so use the code
   from the current boot only.
3. Open `http://<miner-ip>:8081/` within 30 minutes of booting.
   Find the address through your router.
4. Enter the code and an SSH public key, a password, or both.

The code has 12 characters from an alphabet without ambiguous characters.
Every form submission counts toward a limit of five attempts per boot.
When the page closes after five unsuccessful attempts or 30 minutes after
boot, the code is removed. Reboot to get a new code if setup is incomplete.

The password needs at least 12 characters (at most 128 bytes) and is stored
as a salted SHA-512 crypt hash. It works only for the serial console and
other local logins; SSH still requires a public key. Set an SSH key if you
want to log in remotely.

**The setup page uses plain HTTP on the LAN.** The code and any password you
submit are not encrypted in transit. Use only a trusted network, or use the
SD card option instead.

After either option succeeds, the miner writes `/etc/mujina-setup-done`,
removes the code and closes port 8081. Later boots do not reopen the page.
Both options accept OpenSSH Ed25519, RSA (2048 bits or more) and ECDSA
(P-256, P-384, P-521) public keys. Key options such as `command=` are not
supported, and key comments are discarded.

Edit `mujina.env` on the SD boot partition to set your pool. The shipped
pool URL and user are empty, so the miner does not mine until you set them.

If you lose access, power off and replace `authorized_keys` on the SD card
from a computer, then boot from that card. At SD boot, a file containing
valid keys replaces the previously imported SSH keys. Include every key you
still want to use. If you entered a key on the setup page, that key is also
saved to this file; append any additional keys to it.
To remove an SSH key completely, edit both `/boot/authorized_keys` and
`/etc/dropbear/authorized_keys`; the NAND installer combines valid keys
from both files.
The boot partition is FAT and anyone holding the card can change it, so keep
physical access to the miner and card under control.
Restarting setup with a long press of the IP Report button is not implemented
and is left for future work.

## Web UI and API

The web UI, JSON feed and metrics listen only on `127.0.0.1:80`.
Use an SSH tunnel:

```sh
ssh -L 8080:127.0.0.1:80 root@mujina-s9
```

Then open http://127.0.0.1:8080. To make the API available on a trusted
LAN, add `MUJINA_API_LISTEN=0.0.0.0:80` to `/boot/mujina.env` and reboot.
The API has no authentication. Remove that line and reboot to return to
localhost only. No firewall runs on the miner.

## Full build

See [`contrib/antminer-s9/image/README.md`](contrib/antminer-s9/image/README.md)
for host requirements.

```sh
sh contrib/antminer-s9/image/build-image.sh --work /path/to/build
```

This builds OpenWrt, a NAND-capable kernel, the miner and
`mujina-s9-guard`, and produces a base SD image. Compiler flags replace
local build folders with neutral names in the miner and guard binaries.
Package that base image as described below to add the FPGA bitstream and
NAND payloads.

## Package a complete image from a base image

This step needs root through sudo to preserve file ownership and device
nodes, plus Python 3, mtools, squashfs-tools, device-tree-compiler,
u-boot-tools, and `mkfs.ubifs` and `ubinize` from mtd-utils.

Build inputs:

- `--base`: the base SD image from `build-image.sh`.
- `--miner`: a stripped, static ARMv7 `mujina-minerd`. For the release
  candidate, check out `c6507dbc06d98bd2a5d26f5140210f800da30b75` and run:

  ```sh
  export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=armv7l-linux-musleabihf-gcc
  export CC_armv7_unknown_linux_musleabihf=armv7l-linux-musleabihf-gcc
  export CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0
  export RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$PWD=/src --remap-path-prefix=/path/to/target=/target"
  cargo build --release --locked -j 2 --target armv7-unknown-linux-musleabihf \
    --bin mujina-minerd --target-dir /path/to/target
  armv7l-linux-musleabihf-strip -o /path/to/mujina-minerd \
    /path/to/target/armv7-unknown-linux-musleabihf/release/mujina-minerd
  ```

- `--guard`: build with `make -C contrib/antminer-s9/guard arm CROSS=armv7l-linux-musleabihf-gcc`.
- `--setup`: build the stripped static ARM setup service with
  `make -C contrib/antminer-s9/setup arm CROSS=armv7l-linux-musleabihf-gcc`,
  then strip `contrib/antminer-s9/setup/mujina-s9-setup.arm` with
  `armv7l-linux-musleabihf-strip`. The full build also compiles and installs it.
- `--kernel`: gzip-compressed `arch/arm/boot/Image` from Linux 6.18.67,
  with all patches in `contrib/antminer-s9/image/openwrt/patches-linux/`.
  Keep the Build 4 kernel configuration and enable `CONFIG_MTD_UBI=y`
  and `CONFIG_UBIFS_FS=y`. The full build produces this kernel.
- `--fpga`: the Build 4 `system.bit.gz`. See the FPGA source archive's
  `BUILD.md` to build a bitstream with Vivado 2017.4.
- `--nand-boot`: a folder containing `boot.bin` and `u-boot.img`, built as
  described in [`contrib/antminer-s9/u-boot/README.md`](contrib/antminer-s9/u-boot/README.md).
- `--mtd-tools`: a folder with static ARMv7 `flash_erase`, `nandwrite`,
  `nanddump`, `ubiattach` and `ubidetach`, plus the mtd-utils `COPYING`
  file. These were built from mtd-utils 2.3.1.

```sh
mkdir -p /path/to/work
python3 contrib/antminer-s9/image/package-rc.py \
  --base /path/to/base.img --miner /path/to/mujina-minerd \
  --guard contrib/antminer-s9/guard/mujina-s9-guard.arm \
  --kernel /path/to/Image.gz --fpga /path/to/system.bit.gz \
  --nand-boot /path/to/nand-boot --mtd-tools /path/to/mtd-tools \
  --setup contrib/antminer-s9/setup/mujina-s9-setup.arm \
  --out /path/to/output --work /path/to/work

sudo sh contrib/antminer-s9/image/verify-image.sh --with-nand \
  /path/to/output/mujina-s9-sdcard-rc2.img
```

## FPGA Build 4

Built with Vivado from mujina-s9-fpga
`83c966e9bbd348e2bbf053de36ff8cce1f80abc8`.
Build ID: 1798293457 (`0x6b2fc7d1`). Worst setup slack 0.694 ns,
worst hold slack 0.023 ns.

| File | SHA-256 |
|------|---------|
| `system.bit` | `08e62eac5ebd143a1ce780666ad7ca5a8d9acee38d9c4a9532dd3e5e44138d00` |
| `system.bin` | `c785383e2aefa800039c7848640d569d2d46e2b2fe5035c748a3390934aec3aa` |
| `system.bit.gz` | `bd1206a9fcb1258bcbec9b79271f17471fafedb96a449d60bce9bbe6e8fdcfef` |

The 10-second FPGA watchdog and `mujina-s9-guard` are unchanged from
Build 4. The programmable logic uses FCLK1 at 100 MHz; the device tree
keeps both FCLK0 and FCLK1 enabled (`fclk-enable = <0x3>`). After a clean
stop of the miner, an armed FPGA watchdog trips about 10 seconds later;
reboot before starting the miner again.

## Install to NAND

Boot from SD and log in over SSH. Read the NAND installation and backup
instructions in
[docs/antminer-s9.md](docs/antminer-s9.md#permanent-nand-installation).
The default backup needs an additional partition with at least 300 MiB
free because NAND is 256 MiB.

```sh
install-nand.sh --dry-run --backup-dir /mnt/data/nand-backup
install-nand.sh --backup-dir /mnt/data/nand-backup
```

The default installer erases every NAND partition, including
`u-boot-env` and any separate saved-settings or overlay partition, before
writing the new system. U-Boot then uses its built-in default environment.
NAND starts with a fresh UBIFS filesystem and no pool configuration.
The installer validates and combines the SSH public keys on the SD card with
the keys installed on the miner, including keys entered through the setup page.
It also copies any root password hash and the setup-done marker to NAND.
If there are no valid credentials, NAND remains unconfigured and starts
first-boot setup. The installer does not copy pool settings or setup codes.
It stops an open setup service before flashing; if installation stops before
completing and setup was not finished, reboot from SD to reopen setup.

The explicit `--map` option writes only the listed partitions and is
meant for restoring a backup; a restored backup also restores its old
settings. Skip it for a fresh installation.

SD boot neither reads NAND settings nor mounts NAND filesystems. Neither
SD nor NAND imports passwords or SSH keys from the bootloader environment.
The SD image ends with 1 MiB of zeros after SquashFS, clearing the start
of an old overlay. For a complete reset of a reused SD card, overwrite the
whole card before writing the image.

## Tests

```sh
make -C contrib/antminer-s9/guard test
make -C contrib/antminer-s9/setup test
for t in contrib/antminer-s9/*.test.sh; do sh "$t" || break; done
```

The setup tests run on the build computer and need Python 3, a C compiler,
libcrypt and ssh-keygen. Python is not installed on the miner.
NAND installer tests also run the setup service on the build computer.

## Open issues

These guard issues remain open and are unchanged in this release:

- G1: no PIC parser resynchronization on a repeated 0x55; the guard also
  retries the disable frame fewer times than the miner.
- G2: an unrequested miner exit with status 0 does not trip the guard.
- G3: the clean-stop path does not check the miner's exit status.
- G4: a stop timeout without reaping, or a waitpid error, returns without
  tripping the guard.
- G5: signals other than SIGTERM and SIGINT terminate the guard by default.

## Distribution

Distribute the full source alongside the image, including the FPGA source,
and keep [`NOTICE`](NOTICE) and the license files. The image contains no
Braiins binaries; the FPGA design uses the public GPL source described in
NOTICE.
