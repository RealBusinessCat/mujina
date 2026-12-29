# Build the Mujina S9 SD and NAND image

Release 2026-12-29 uses the unchanged mujina-s9-fpga Build 4 bitstream
and the frozen mujina-minerd source at
`8c531fcbff2c56d5bd40f1e7d89ab5b1162a6cd3`. The recipe itself can also build
the miner from its own checkout.

## First access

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

The initial username and password are both `root`. The image stores only a
salted SHA-512 crypt hash of this password. Log in on the serial console or
with `ssh root@mujina-s9`, using the hostname or the address shown by your
router, and run `passwd` to change the password. Every interactive SSH and console login shows the warning above, even after
the password is changed. The warning does not prevent login.

Failsafe mode uses the same saved password and SSH keys. Neither normal boot
nor failsafe mode opens an unauthenticated shell.

### Optional: import SSH keys from the SD card

1. On your computer, create an SSH key if you do not have one:
   `ssh-keygen -t ed25519`.
2. After writing the image to the SD card, copy your **public** key
   (`~/.ssh/id_ed25519.pub`) to the top of the card's FAT boot partition
   and name the copy `authorized_keys`. Never copy the private key.
   Put one key on each line if you want several keys.
3. Boot the miner and connect with `ssh root@mujina-s9`.

On every boot, before SSH starts, the miner adds valid keys from
`/boot/authorized_keys` to `/etc/dropbear/authorized_keys` that are not already
there. Existing entries, including keys added later over SSH, are preserved.
If the merged installed file would exceed 128 KiB, or the installed file cannot
be read, the import fails and leaves the installed file unchanged.

To remove a key, edit the miner's `/etc/dropbear/authorized_keys`, not the SD
file. Deleting a key only from the SD card does not revoke it. If the same key
remains on the SD card, the next boot adds it again, so remove it from both
files to revoke it permanently.
It accepts OpenSSH Ed25519, RSA (2048 bits or more) and ECDSA
(P-256, P-384, P-521) public keys. Key options such as `command=` are not
supported, and key comments are discarded. Invalid keys are logged by line
number, without their contents, and ignored. Importing a key does not change
the root password.

To disable password login over SSH after importing and testing a key, run:

```sh
uci set dropbear.main.PasswordAuth='off'
uci set dropbear.main.RootPasswordAuth='off'
uci commit dropbear
/etc/init.d/dropbear restart
```

The serial console still requires the root password.

Edit `mujina.env` on the SD boot partition to set your pool. The shipped
pool URL and user are empty, so the miner does not mine until you set them.

If you lose access to SSH, power off and add a new public key to
`authorized_keys` on the SD card from a computer, then boot from that card.
The new key is added without removing existing keys.

The boot partition is FAT and anyone holding the card can change it, so keep
physical access to the miner and card under control.

## Web UI and API

By default, the web UI, JSON feed and metrics listen on `0.0.0.0:80`.
Open <http://<miner-ip>/> from the same network. `MUJINA_API_LISTEN` in
`/boot/mujina.env` overrides this address.

- Network access: `MUJINA_API_LISTEN=0.0.0.0:80`, then open <http://<miner-ip>/>.
- Local-only access: `MUJINA_API_LISTEN=127.0.0.1:80`.

After changing the setting, run `/etc/init.d/mujina-minerd restart`.

If `MUJINA_API_LISTEN` is empty, invalid, or misspelled, the init script uses
`127.0.0.1:80` and writes a warning to the system log and `/boot/mujina.log`.
The fallback overrides any other listener entries in the same file. If the
setting is absent entirely, the default remains `0.0.0.0:80`.
Valid values are an IPv4 address or hostname, optionally followed by `:port`,
or a bracketed IPv6 address followed by `:port`. Ports must be from 1 to 65535.

For local-only access from another computer, use an SSH tunnel:

```sh
ssh -L 8080:127.0.0.1:80 root@mujina-s9
```

Then open <http://127.0.0.1:8080>. The API has no authentication.
No firewall runs on the miner.

## Full build

See [`contrib/antminer-s9/image/README.md`](contrib/antminer-s9/image/README.md)
for host requirements.

```sh
sh contrib/antminer-s9/image/build-image.sh --work /path/to/build
```

This builds OpenWrt, a NAND-capable kernel, the miner,
`mujina-s9-guard` (with the OpenWrt GCC 15.3.0 toolchain) and the NAND boot
stage (`WORK/nand-boot/boot.bin` and `u-boot.img`, with Debian's
`arm-linux-gnueabihf` gcc 14.2.0-19 and binutils 2.44), and produces a base SD
image. The guard and NAND boot stage must match the pinned hashes in
`contrib/antminer-s9/guard/mujina-s9-guard.arm.sha256` and
`contrib/antminer-s9/u-boot/nand-boot.sha256`, or the build stops. Compiler flags replace
local build folders with neutral names in the miner and guard binaries.
Package that base image as described below to add the FPGA bitstream and
NAND payloads.

## Package a complete image from a base image

This step needs root through sudo to preserve file ownership and device
nodes, plus Python 3, mtools, squashfs-tools, device-tree-compiler,
u-boot-tools, and `mkfs.ubifs` and `ubinize` from mtd-utils.

Build inputs:

[PROVENANCE.md](PROVENANCE.md) records where each pinned Release 2026-12-29 input comes from,
how to verify it, and whether it can currently be rebuilt bit for bit.

- `--base`: the base SD image from `build-image.sh`.
- `--miner`: a stripped, static ARMv7 `mujina-minerd`. For Release 2026-12-29, check out `8c531fcbff2c56d5bd40f1e7d89ab5b1162a6cd3` and run:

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

  The Release 2026-12-29 ARM `mujina-minerd` binary has SHA-256 `625f60ee89e1eeacb4662e5598449d5b753eeaf68f1ae6dc7ba22486e3b6be13`.

- `--guard`: `WORK/guard/mujina-s9-guard.arm` from the full build (OpenWrt GCC 15.3.0, stripped;
  SHA-256 `f40966e51ebfcf9bef589377ff29d486250de2f8f431b98c413c091f4504e243`).
- `--ssh-keys`: build the stripped static ARM SSH key importer with
  `make -C contrib/antminer-s9/ssh-keys arm CROSS=armv7l-linux-musleabihf-gcc`,
  then strip `contrib/antminer-s9/ssh-keys/mujina-s9-keys.arm` with
  `armv7l-linux-musleabihf-strip` and remove its `.comment` section with
  `armv7l-linux-musleabihf-objcopy -R .comment`.
  The full build and packaging steps also perform this stripping.
- `--kernel`: gzip-compressed `arch/arm/boot/Image` from Linux 6.18.67,
  with all patches in `contrib/antminer-s9/image/openwrt/patches-linux/`.
  Keep the Build 4 kernel configuration and enable `CONFIG_MTD_UBI=y`
  and `CONFIG_UBIFS_FS=y`. The full build produces this kernel.
- `--busybox` and `--kernel-modules`: use these together when replacing BusyBox
  and rebuilding the kernel from an older base image. Supply the stripped BusyBox
  1.38.0 built with the patches in `contrib/antminer-s9/image/openwrt/patches-busybox/`
  and a flat folder containing the matching stripped modules `fat.ko`, `msdos.ko`,
  `nls_utf8.ko`, `scsi_common.ko`, `scsi_mod.ko`, `sd_mod.ko` and `vfat.ko`, plus
  `modules.builtin` and `modules.builtin.modinfo` prepared as OpenWrt installs them.
  These options remove the USB packages and update the installed-package records.
  Disable Multipath TCP, multicast routing, IPsec/XFRM and USB as recorded in
  the published `linux-6.18.67.config`. USB sticks do not work with this kernel.
- `--fpga`: the Build 4 `system.bit.gz`. See the FPGA source archive's
  `BUILD.md` to build a bitstream with Vivado 2017.4.
- `--nand-boot`: `WORK/nand-boot` from the full build, containing `boot.bin` and
  `u-boot.img` built by `contrib/antminer-s9/u-boot/build-nand-uboot.sh` as described in
  [`contrib/antminer-s9/u-boot/README.md`](contrib/antminer-s9/u-boot/README.md).
- `--mtd-tools`: a folder with static ARMv7 `flash_erase`, `nandwrite`,
  `nanddump`, `ubiattach` and `ubidetach`, plus the mtd-utils `COPYING`
  file. These were built from mtd-utils 2.3.1.

```sh
mkdir -p /path/to/work
python3 contrib/antminer-s9/image/package-rc.py \
  --base /path/to/base.img --miner /path/to/mujina-minerd \
  --guard /path/to/build/guard/mujina-s9-guard.arm \
  --busybox /path/to/busybox --kernel-modules /path/to/modules \
  --kernel /path/to/Image.gz --fpga /path/to/system.bit.gz \
  --nand-boot /path/to/build/nand-boot --mtd-tools /path/to/mtd-tools \
  --ssh-keys contrib/antminer-s9/ssh-keys/mujina-s9-keys.arm \
  --out /path/to/output --work /path/to/work

sudo sh contrib/antminer-s9/image/verify-image.sh --with-nand \
  /path/to/output/mujina-s9-release-20261229.img
```

## Reproducible build settings

The full build fixes the time to the pinned OpenWrt commit
(`SOURCE_DATE_EPOCH=1797441308`), uses `LC_ALL=C` and `TZ=UTC`, and starts
with `umask 022`. Kernel and U-Boot builds use the identity `builder` and
`buildhost` and a timestamp derived from that epoch. The kernel and its modules
always use `-fno-caller-saves`.

Packaging recalculates the kernel and vDSO build IDs from the stripped kernel,
because the linker also includes debug information that records the build directory.
It then compresses the kernel with a zero gzip timestamp.

Packaging fixes the FAT volume identifier and directory times, SquashFS times,
UBIFS UUID, UBI image sequence and FIT timestamp. The restore image also uses
fixed ext4 UUID, directory hash seed and timestamps. Put the full build's
`WORK/openwrt-build/staging_dir/host/bin` first on `PATH` when packaging:
OpenWrt's `mkfs.ubifs` sorts directory entries and uses the fixed timestamp
when writing UBIFS inodes.

OpenWrt does not generate a per-build package-signing key or sign the packages
and firmware during this build. The official OpenWrt keyring remains installed,
and runtime package signature checking remains enabled. Installing a separately
built unsigned package therefore requires the owner's explicit action.
Release downloads are still verified separately against `SHA256SUMS`.

The image does not include OpenWrt's `nand-utils` or `ubi-utils` packages.
The packaging step installs only the five separate static mtd-utils programs
needed for installation, backup and recovery: `flash_erase`, `nandwrite`,
`nanddump`, `ubiattach` and `ubidetach`. Omitting the additional packages also
omits `ubihealthd`; the kernel's own UBI wear leveling is unchanged.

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

Verify the packed and unpacked bitstream with:

```sh
sha256sum system.bit.gz
gzip -dc system.bit.gz | sha256sum
```

The 10-second FPGA watchdog and `mujina-s9-guard` are unchanged from
Build 4. The programmable logic uses FCLK1 at 100 MHz; the device tree
keeps both FCLK0 and FCLK1 enabled (`fclk-enable = <0x3>`). After a clean
stop of the miner, an armed FPGA watchdog trips about 10 seconds later;
reboot before starting the miner again.

## Install to NAND

Boot from SD and log in over SSH. Read the NAND installation and backup
instructions in
[docs/antminer-s9.md](docs/antminer-s9.md#permanent-nand-installation).
For a backup copied to another computer, follow
[the SSH NAND backup procedure](docs/nand-ssh-backup.md).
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
Every default NAND installation mounts the new NAND filesystem, writes the
login credentials and checks the result:

| Current SD password | NAND password |
|---|---|
| A valid changed password hash | The same changed password hash |
| The default password | The default password, with a warning |
| Locked, with at least one valid SSH key | Locked; the transferred SSH keys provide access |
| Locked, with no valid SSH key | The default password, with a warning |
| Empty, missing, unreadable or corrupt shadow file | The default password, with a warning |

Installed keys and new valid SD keys are merged into NAND
`/etc/dropbear/authorized_keys` in every case. A missing or corrupt NAND
`/etc/shadow` is recreated with the selected password. If the default password
hash file is missing or invalid, or the installed SSH keys cannot be read,
the installer stops before erasing NAND. If writing or verifying NAND
credentials fails, the installer reports failure; keep booting from SD.
A custom `--map` restore writes its payloads exactly as supplied and keeps
the credentials stored in those backup payloads.
Every default NAND installation also copies these files from the SD card's
`/boot` to the same paths in the NAND filesystem and verifies each copy:

- `/boot/mac-address.txt`: the miner's Ethernet MAC address.
- `/boot/mujina-tune.conf`: the saved autotuning profile.
- `/boot/mujina.env`: pool, worker, listener and other miner settings, including
  any pool credentials stored there.

`/boot/mujina.env` and `/boot/mujina-tune.conf` are stored on NAND with mode 600;
`/boot/mac-address.txt` uses mode 644. An absent source file is skipped.
A symbolic link or another non-regular source or destination file causes the
copy to fail. The installer does not copy SSH server configuration.
A custom `--map` restore does not transfer these files from SD.

The explicit `--map` option writes only the listed partitions and is
meant for restoring a backup; a restored backup also restores its old
settings. Skip it for a fresh installation.

SD boot neither reads NAND settings nor mounts NAND filesystems. Neither
SD nor NAND imports passwords or SSH keys from the bootloader environment.
The SD image ends with 1 MiB of zeros after SquashFS, clearing the start
of an old overlay. For a complete reset of a reused SD card, overwrite the
whole card before writing the image.

### Writing the UBI root filesystem

The root filesystem is a complete UBI image made by `ubinize`: every used
eraseblock already contains its UBI erase-counter and volume headers.
`nandwrite -p` copies those bytes and pads the final page to 2048 bytes.
Because the written bytes are unchanged, readback can be checked against the
payload's SHA-256. This uses the same tools and procedure as the other
NAND partitions.

- **Erase counters:** this is a clean replacement of the NAND system.
  `flash_erase` erases the partition first, and the new UBI image starts with
  the counters stored by `ubinize` (normally zero). UBI reads those counters
  when attaching, assigns the mean counter to remaining erased blocks, and
  increments counters as it erases blocks later. Losing the previous counters
  does not prevent attachment or later wear leveling, but it does lose the
  history of earlier wear. `ubiformat` preserves that history; however, it
  changes the written headers, preventing an exact SHA-256 readback comparison,
  and would require adding another tool to the image. The simpler verified
  write is retained for this reason.
- **Bad blocks:** before erasing, the installer checks that each payload fits
  in the space remaining after known bad blocks and bad-block-table blocks.
  It does not erase the bad-block-table blocks at the end of the chip.
  `flash_erase` skips bad blocks. `nandwrite` skips them by default and
  `nanddump` skips the same blocks during readback. UBI also skips bad blocks
  and maps logical eraseblocks to good physical blocks. A write error stops
  the installation; `nandwrite` is not run with `--markbad`, so a newly failing
  block stops the install rather than being marked bad automatically.
- The first NAND boot must include the kernel-log check in
  [docs/antminer-s9.md](docs/antminer-s9.md#first-nand-boot-check).
  Cold boot from NAND has not yet been tested on hardware.

## Tests

```sh
make -C contrib/antminer-s9/guard test
make -C contrib/antminer-s9/ssh-keys test
make -C contrib/antminer-s9/ssh-keys clean
make -C contrib/antminer-s9/ssh-keys test CFLAGS='-std=c11 -Wall -Wextra -Werror -g -fsanitize=address,undefined'
for t in contrib/antminer-s9/*.test.sh; do sh "$t" || break; done
python3 contrib/antminer-s9/nand-backup-doc.test.py
python3 contrib/antminer-s9/image/check-dropbear.py
python3 contrib/antminer-s9/image/build-reproducibility.test.py
```

The SSH key, login and warning tests run on the build computer and need
Python 3, a C compiler, libcrypt and ssh-keygen. Python is not installed on
the miner. NAND installer tests also run the key importer on the build computer.

## Open issues

Before a public release, these items remain open:

- Prove that a full kernel and image build from the recipe reproduces the release image.
- Expand the SBOM to cover the operating system image.
- Sign `SHA256SUMS` after the owner decides which signing key to use.
- Run a full CVE scan, including Dropbear 2026.95.
- Update Dropbear when a release fixes CVE-2026-159627. This release mitigates it by starting Dropbear with `-k`, which disables remote forwarding on SD and NAND boots in normal and failsafe mode. It also uses `-j` in all of these modes to disable local forwarding. See [RELEASE-NOTES.md](RELEASE-NOTES.md#ssh-port-forwarding).

These guard issues remain open and are unchanged in this release:

- G1: no PIC parser resynchronization on a repeated 0x55; the guard also
  retries the disable frame fewer times than the miner.
- G2: an unrequested miner exit with status 0 does not trip the guard.
- G3: the clean-stop path does not check the miner's exit status.
- G4: a stop timeout without reaping, or a waitpid error, returns without
  tripping the guard.
- G5: signals other than SIGTERM and SIGINT terminate the guard by default.

## Verify downloads

The release signing key is RealBusinessCat's Ed25519 public key, supplied as
`mujina-s9-release-signing-key.asc` in the distribution files. Its fingerprint is:

```text
4DCE53B1F3E884F5EB74697B13249B8E42580A9D
```

`SHA256SUMS.asc` will be added after signing. After downloading the release
files, import the key and check its fingerprint:

```sh
gpg --import mujina-s9-release-signing-key.asc
gpg --fingerprint 4DCE53B1F3E884F5EB74697B13249B8E42580A9D
```

Continue only if the fingerprint shown is exactly
`4DCE53B1F3E884F5EB74697B13249B8E42580A9D`. Then verify the signature and the files:

```sh
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum -c SHA256SUMS
```

Do not use the files unless GPG reports a good signature from this key and
every file passes the checksum check.

## Distribution

Distribute the full source alongside the image, including the FPGA source,
and keep [`NOTICE`](NOTICE) and the license files. The image contains no
Braiins binaries; the FPGA design uses the public GPL source described in
NOTICE.
