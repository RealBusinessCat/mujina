# Provenance of the pinned Release 2026-12-29 inputs

The Release 2026-12-29 SD and restore images are built by a full clean build
with `build-image.sh`, then packaged with `package-rc.py`. The full build compiles
the guard and the NAND boot stage from source and checks them against pinned hashes.
The miner, the FPGA bitstream and the five static mtd-utils programs remain pinned
prebuilt inputs. This file records where each input comes from, how to verify it,
and whether it can be rebuilt bit for bit.

Every hash below is SHA-256. The same hashes appear in the release `bom.json`.

| Input | Installed as | SHA-256 | Rebuilt bit for bit? |
|---|---|---|---|
| `mujina-minerd` | `/usr/bin/mujina-minerd` | `625f60ee89e1eeacb4662e5598449d5b753eeaf68f1ae6dc7ba22486e3b6be13` | Yes, two independent builds |
| `mujina-s9-guard.arm` (built by `build-image.sh`) | `/usr/bin/mujina-s9-guard` | `f40966e51ebfcf9bef589377ff29d486250de2f8f431b98c413c091f4504e243` | Yes |
| `system.bit.gz` (FPGA Build 4) | `/boot/system.bit.gz` | `bd1206a9fcb1258bcbec9b79271f17471fafedb96a449d60bce9bbe6e8fdcfef` | No (proprietary toolchain, build ID embedded) |
| NAND `boot.bin` (built by `build-image.sh`) | NAND payload | `d119667c90f7cc6025bdc25b5d653ea28de1e856a4ca9545f747e7d6b8679cf6` | Yes |
| NAND `u-boot.img` (built by `build-image.sh`) | NAND payload | `3451cdf80206c5f890325f157d82af88d2762d0935d127928823e788b725ef42` | Yes |
| `flash_erase` | `/usr/sbin/flash_erase` | `dac93db61f09f2d498592aa98d9a09fde54b16ab48d77cf42fc843374b2eaff0` | Yes |
| `nandwrite` | `/usr/sbin/nandwrite` | `2426586ad82a20936d4ff06cd65705be509786bb9e69755dc4ce3929eda7317d` | Yes |
| `nanddump` | `/usr/sbin/nanddump` | `9d42105bf1a0a1bb0f6fa78978e31d3279a17624ea8e96797a08bcc80af1c4da` | Yes |
| `ubiattach` | `/usr/sbin/ubiattach` | `aa1879d273f6c45f47d9641182c11ced16a6f8607e796bb0f2273b57d79665cd` | Yes |
| `ubidetach` | `/usr/sbin/ubidetach` | `c1172e80af864b24a384b89c7caab6a2c6945a9ce77ca2fa6a8026624b67093b` | Yes |

Verify any installed copy with `sha256sum` and compare it with this table.

## mujina-minerd

- Source: mujina-miner commit `8c531fcbff2c56d5bd40f1e7d89ab5b1162a6cd3`, published as
  `mujina-miner-8c531fc-source.tar.gz`, with the vendored crates in
  `rust-crates-c6507db.tar` (`Cargo.lock` pins every crate).
- Toolchain: Rust 1.100.0 for `armv7-unknown-linux-musleabihf`, linked with the
  musl.cc `armv7l-linux-musleabihf-gcc` 11.2.1 (20211120) cross compiler.
- Build: the `cargo build --release --locked -j 2 --target armv7-unknown-linux-musleabihf --bin mujina-minerd`
  command in [BUILD.md](BUILD.md) (section "Package a complete image from a base image"),
  run offline with `--remap-path-prefix` for the Cargo home, the source folder and the
  target folder. Then run `armv7l-linux-musleabihf-strip`.
- Reproducibility: two independent builds, in different folders, both produced
  `625f60ee…`.
- `build-image.sh` also compiles a miner from the recipe checkout, but that binary
  is not shipped. Its hash differs because its source folder and path remapping
  differ. Packaging installs only the pinned binary above.

## mujina-s9-guard

- Source: `contrib/antminer-s9/guard/mujina-s9-guard.c` and its `Makefile` (target `arm`:
  `-std=c11 -Wall -Wextra -Werror -O2 -static`), unchanged since commit `3911020`.
- Toolchain: OpenWrt GCC 15.3.0 (`toolchain-357d8dbb03`), built by the full build from the
  pinned OpenWrt commit.
- Build: `build-image.sh` builds the OpenWrt tools and toolchain first, then runs
  `make -C WORK/guard arm CROSS="TOOLCHAIN/bin/arm-openwrt-linux-muslgnueabi-gcc -ffile-prefix-map=WORK=/build"`
  and `arm-openwrt-linux-muslgnueabi-strip`. It stops unless the result matches
  `contrib/antminer-s9/guard/mujina-s9-guard.arm.sha256`.
- Reproducibility: builds in different folders produce `f40966e5…`, byte-identical to the
  FPGA Build 4 guard used in earlier images. The image's guard is therefore unchanged.

## FPGA bitstream (Build 4)

- Source: mujina-s9-fpga commit `83c966e9bbd348e2bbf053de36ff8cce1f80abc8`, published as
  `mujina-s9-fpga-83c966e-source.tar.gz`. Build steps are in `BUILD-FPGA.md`.
- Toolchain: Xilinx Vivado 2017.4. Build ID 1798293457 (`0x6b2fc7d1`).
- Hashes: `system.bit.gz` `bd1206a9fcb1258bcbec9b79271f17471fafedb96a449d60bce9bbe6e8fdcfef`;
  unpacked `system.bit` `08e62eac5ebd143a1ce780666ad7ca5a8d9acee38d9c4a9532dd3e5e44138d00`;
  `system.bin` `c785383e2aefa800039c7848640d569d2d46e2b2fe5035c748a3390934aec3aa`.
  Verify with `sha256sum system.bit.gz` and `gzip -dc system.bit.gz | sha256sum`.
- The design includes code published by Braiins (Copyright (C) 2019-2020 Braiins
  Systems s.r.o.) under GPL-3.0. See `NOTICE-FPGA` and `LICENSE-FPGA`.
- **Not reproducible bit for bit.** Vivado is proprietary, and each run stamps a new
  build ID into the bitstream. A rebuild from the same source gives a different bitstream hash.
  Verify the shipped bitstream by its hashes.

## NAND boot stage (boot.bin and u-boot.img)

- Source: U-Boot v2026.04 (`u-boot-2026.04.tar.bz2`, the archive OpenWrt downloads; the
  release `upstream-sources` include it) with
  `contrib/antminer-s9/u-boot/antminer-s9-nand-boot.patch` (OpenWrt's Antminer S9 patch plus
  the NAND boot changes). Applied to the pristine archive, this patch gives exactly the source
  tree of the hardware-tested NAND boot stage.
- Configuration: `bitmain_antminer_s9_defconfig` merged with `nand-boot.config`. The resolved
  `.config` must equal `nand-boot.full.config`, the configuration of the hardware-tested build.
- Toolchain: Debian `gcc-arm-linux-gnueabihf` 14.2.0-19 and binutils 2.44, the compiler of the
  hardware-tested build. `build-nand-uboot.sh` checks both version strings.
- Build: `build-image.sh` runs `contrib/antminer-s9/u-boot/build-nand-uboot.sh` with
  `SOURCE_DATE_EPOCH=1797441308`, `TZ=UTC` and an empty `.scmversion`. It stops unless the
  outputs match `nand-boot.sha256`.
- Reproducibility: builds in different folders are byte-identical. Compared with the earlier
  prebuilt stage (`boot.bin` `462ebd15…`, `u-boot.img` `ed37cae1…`), only the build date
  differs: `Dec 16 2026 - 17:15:08 +0000` instead of `Dec 22 2026 - 15:16:18 -0500`. That is
  7 bytes of the version string in `boot.bin`, and in `u-boot.img` the same string plus the
  image header's timestamp and its two CRCs (18 bytes). Code, default environment, load and
  entry address (`0x4000000`) and sizes are identical.
- Safety check: the NAND boot stage writes NAND `mtd0` and `mtd1`, so a faulty build could
  leave the miner unbootable. Apart from the build-date string, the image header's timestamp
  and its two CRCs, the source-built files are byte-for-byte the hardware-tested stage.

## SD boot stage (boot.bin and u-boot.img on the SD card)

- Source: U-Boot v2026.04 from OpenWrt's `uboot-zynq` package (`antminer-s9` variant) at the
  pinned OpenWrt commit, with OpenWrt's patches. The full build compiles it from source with
  OpenWrt GCC 15.3.0; nothing is pinned as a prebuilt file.
- Build date: OpenWrt sets `SOURCE_DATE_EPOCH` to the pinned OpenWrt commit time, so the
  banner always reads `Dec 16 2026 - 17:15:08 +0000`. That date is the commit time, not
  the date of a prebuilt file.
- Hashes: `boot.bin` `a6452412bd53d3cc6023bde56bd73862df8ae7b798b8021d570d4b11b0f5fa86`,
  `u-boot.img` `60dcb72a606de829138b01b4b8da76ba9d075f912be60c1169907a3544bc6db1`.
  Clean builds in different folders and time zones produce these same bytes, and they are
  identical to the SD boot stage of the previous release image.

## Static mtd-utils programs

`flash_erase`, `nandwrite`, `nanddump`, `ubiattach` and `ubidetach` are the only
NAND tools in the image. The installer, backup and recovery procedures use them.

- Source: mtd-utils 2.3.1, `mtd-utils-2.3.1.tar.bz2`
  (`03d9dc58ad10ea3549d9528f6b17a44d8944e18e96c0f31474f9f977078b83dc`), included in the
  release `upstream-sources`. The mtd-utils `COPYING` file is installed in
  `/usr/share/licenses/mtd-utils/`.
- Toolchain: the musl.cc `armv7l-linux-musleabihf-gcc` 11.2.1 (20211120) cross compiler.
- Build:

  ```sh
  tar -xjf mtd-utils-2.3.1.tar.bz2
  cd mtd-utils-2.3.1
  ./configure --host=armv7l-linux-musleabihf --without-jffs --without-ubifs \
    --without-lsmtd --without-xattr --without-lzo --without-zstd --without-crypto \
    --disable-unit-tests CFLAGS="-Os -march=armv7-a -mfpu=neon -mfloat-abi=hard" \
    LDFLAGS=-static
  make flash_erase nandwrite nanddump ubiattach ubidetach
  for t in flash_erase nandwrite nanddump ubiattach ubidetach; do
    armv7l-linux-musleabihf-strip -o "../$t" "$t"
  done
  ```

  `configure` requires a `pkg-config` program, but these options use no
  libraries found through it. Without one installed, add `PKG_CONFIG=/bin/true`.
- Reproducibility: rebuilding with these steps from the published source archive and
  the same compiler produced all five binaries bit for bit, with the hashes in the
  table above.
