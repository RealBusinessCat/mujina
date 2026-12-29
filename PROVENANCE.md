# Provenance of the pinned Release 2026-12-29 inputs

The Release 2026-12-29 SD and restore images were built with recipe commit
`b811ef59a8948de9288fe6bb3a4ea95357ce66fe`: a full clean OpenWrt build with
`build-image.sh`, then packaging with `package-rc.py`. Packaging adds the pinned,
prebuilt inputs below. This file records where each comes from, how to verify it,
and whether it can currently be rebuilt bit for bit.

Every hash below is SHA-256. The same hashes appear in the release `bom.json`.

| Input | Installed as | SHA-256 | Rebuilt bit for bit? |
|---|---|---|---|
| `mujina-minerd` | `/usr/bin/mujina-minerd` | `625f60ee89e1eeacb4662e5598449d5b753eeaf68f1ae6dc7ba22486e3b6be13` | Yes, two independent builds |
| `mujina-s9-guard.arm` (pinned, not in git) | `/usr/bin/mujina-s9-guard` | `f40966e51ebfcf9bef589377ff29d486250de2f8f431b98c413c091f4504e243` | Not yet shown |
| `system.bit.gz` (FPGA Build 4) | `/boot/system.bit.gz` | `bd1206a9fcb1258bcbec9b79271f17471fafedb96a449d60bce9bbe6e8fdcfef` | No (proprietary toolchain, build ID embedded) |
| NAND `boot.bin` | NAND payload | `462ebd154e2fdb11bb52728a0f8820404797abb5512a16d5025d5a9b7d7e351b` | No (build time embedded) |
| NAND `u-boot.img` | NAND payload | `ed37cae1e9a07f2cafa5dd14bc0f2c56e0f4b322106ca1ec06fc06df2e7a395f` | No (build time embedded) |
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

- Source: `contrib/antminer-s9/guard/mujina-s9-guard.c` and its `Makefile` (target `arm`).
  The source was committed in `3911020` (2026-12-26) and has not changed since.
- Binary: the FPGA Build 4 guard, built on 2026-12-26 shortly before that commit. It is a
  pinned local input, not tracked in git (`contrib/antminer-s9/guard/.gitignore` lists
  `mujina-s9-guard.arm`). Packaging takes it with `--guard`.
- Toolchain: the binary records `OpenWrt GCC 15.3.0 toolchain-357d8dbb03`, the musl
  toolchain of the pinned OpenWrt commit. It is a static, stripped ARMv7 program.
- Rebuild: after a full build, run
  `make -C contrib/antminer-s9/guard arm CROSS=<OpenWrt toolchain>/bin/arm-openwrt-linux-muslgnueabi-gcc`,
  then strip the result.
- **Not yet reproduced bit for bit.** The exact compiler command used for the shipped
  binary was not recorded, and no rebuild with the OpenWrt toolchain has been compared
  with it. All 25 string literals of the committed source appear in the binary, which is
  consistent with it but does not prove they match. `build-image.sh` builds a guard with the
  musl.cc 11.2.1 compiler (`b261d2682f2a97945751c6a76a9f34e20ba74e164202346e48cd4cbd14e76a3f`,
  identical in both clean builds), but packaging ships the pinned binary. Until a rebuild
  matches, verify the guard by its hash, by `make -C contrib/antminer-s9/guard test`,
  and by reviewing the source.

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
- **Not reproducible bit for bit.** Vivado is proprietary, and each run embeds a new
  build ID. A rebuild from the same source gives a different bitstream hash.
  Verify the shipped bitstream by its hashes.

## NAND boot stage (boot.bin and u-boot.img)

- Source: U-Boot v2026.04 with OpenWrt's `uboot-zynq` Antminer S9 patch and the NAND
  boot changes. The recipe records these as
  `contrib/antminer-s9/u-boot/antminer-s9-nand-boot.patch` and `nand-boot.config`.
  Build steps are in [contrib/antminer-s9/u-boot/README.md](contrib/antminer-s9/u-boot/README.md).
  The U-Boot 2026.04 source archive is in the release `upstream-sources`.
- Toolchain: Debian `arm-linux-gnueabihf-gcc` 14.2.0-19.
- The binaries report `U-Boot 2026.04 (Dec 22 2026 - 15:16:18 -0500)` and
  `U-Boot SPL 2026.04 (Dec 22 2026 - 15:16:18 -0500)`.
- **Not reproducible bit for bit.** The build embedded the local build time and time
  zone, because `SOURCE_DATE_EPOCH` was not set. It has not been rebuilt from the
  recipe's combined patch for comparison. Verify the shipped files by their hashes and
  version strings. A future rebuild should set `SOURCE_DATE_EPOCH`.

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
