#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 RealBusinessCat and Mujina contributors
#
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# build-image.sh: build the Mujina Antminer S9 microSD card image.
#
# Usage:
#   sh contrib/antminer-s9/image/build-image.sh [options]
#
# Options:
#   --work DIR       build folder outside this repository
#                    (default: ${TMPDIR:-/tmp}/mujina-s9-image-build)
#   --openwrt DIR    existing OpenWrt git checkout (default: clone it)
#   --jobs N         parallel jobs for OpenWrt (default: 4)
#   --out FILE       output image (default: DIR/mujina-s9-sdcard.img)
#   --force          replace FILE if it already exists
#   --allow-dirty    build even if this checkout has uncommitted changes
#
# The miner program is built from this checkout. The image is built
# without an FPGA bitstream: it needs system.bit.gz on the boot
# partition, which is not included. Without it the miner program does
# not start. See README.md.

set -eu

# Use the same permissions, locale and time in every full build.
# The epoch is the commit time of the pinned OpenWrt source below.
umask 022
export LC_ALL=C LANG=C TZ=UTC PYTHONHASHSEED=0
export SOURCE_DATE_EPOCH=1797441308
export KBUILD_BUILD_USER=builder KBUILD_BUILD_HOST=buildhost KBUILD_BUILD_VERSION=0
KBUILD_BUILD_TIMESTAMP=$(date -u -d "@$SOURCE_DATE_EPOCH" '+%a %b %e %H:%M:%S %Y')
export KBUILD_BUILD_TIMESTAMP

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../../.." && pwd)
CONTRIB=$(cd "$HERE/.." && pwd)

# Pinned sources.
OPENWRT_URL=https://github.com/openwrt/openwrt.git
OPENWRT_COMMIT=b46cd5b9d451a27891431e1f0dbfa0abb2313943
TARGET=armv7-unknown-linux-musleabihf

WORK=${TMPDIR:-/tmp}/mujina-s9-image-build
OPENWRT=""
JOBS=4
OUT=""
FORCE=0
ALLOW_DIRTY=0

# System tools such as mkfs.fat live in sbin, which is not always on PATH.
PATH=$PATH:/usr/local/sbin:/usr/sbin:/sbin
export PATH

die() { echo "build-image.sh: $*" >&2; exit 1; }

[ "$(id -u)" -ne 0 ] || die "do not run as root"

while [ $# -gt 0 ]; do
	case "$1" in
		--work) [ $# -ge 2 ] || die "--work needs a folder"; WORK=$2; shift 2 ;;
		--openwrt) [ $# -ge 2 ] || die "--openwrt needs a folder"; OPENWRT=$2; shift 2 ;;
		--jobs) [ $# -ge 2 ] || die "--jobs needs a number"; JOBS=$2; shift 2 ;;
		--out) [ $# -ge 2 ] || die "--out needs a file"; OUT=$2; shift 2 ;;
		--force) FORCE=1; shift ;;
		--allow-dirty) ALLOW_DIRTY=1; shift ;;
		-h|--help) sed -n '4,17p' "$0"; exit 0 ;;
		*) die "unknown option: $1" ;;
	esac
done

for tool in git make gcc g++ sha256sum patch gzip armv7l-linux-musleabihf-objcopy mcopy mdir mkfs.fat unzip \
	cargo rustc armv7l-linux-musleabihf-gcc armv7l-linux-musleabihf-strip arm-linux-gnueabihf-gcc; do
	command -v "$tool" >/dev/null 2>&1 || die "missing tool: $tool (see README.md, Requirements)"
done

# Record which source this build uses. An exported tree has no git data.
if git -C "$REPO" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
	src=$(git -C "$REPO" describe --always --dirty 2>/dev/null || git -C "$REPO" rev-parse --short HEAD)
	echo "Source commit: $src"
	if [ -n "$(git -C "$REPO" status --porcelain)" ] && [ "$ALLOW_DIRTY" -eq 0 ]; then
		die "this checkout has uncommitted changes; commit them or pass --allow-dirty"
	fi
else
	echo "Source commit: unknown (this source tree has no git data)"
fi

mkdir -p "$WORK"
WORK=$(cd "$WORK" && pwd)
case "$WORK/" in
	"$REPO/"*) die "--work must be outside the repository: $WORK" ;;
esac
[ -n "$OUT" ] || OUT=$WORK/mujina-s9-sdcard.img
case "$OUT" in
	/*) ;;
	*) OUT=$PWD/$OUT ;;
esac
out_dir=$(dirname "$OUT")
[ -d "$out_dir" ] || die "output folder does not exist: $out_dir"
OUT=$(cd "$out_dir" && pwd)/$(basename "$OUT")
[ ! -d "$OUT" ] || die "output path is a folder: $OUT"
if [ -e "$OUT" ] && [ "$FORCE" -eq 0 ]; then
	die "output already exists: $OUT (pass --force to replace it)"
fi
trap 'rm -f "$OUT.partial"' EXIT
DL=$WORK/dl
mkdir -p "$DL"


# --- OpenWrt source ------------------------------------------------------
if [ -z "$OPENWRT" ]; then
	OPENWRT=$WORK/openwrt
	if [ ! -d "$OPENWRT/.git" ]; then
		echo "Cloning OpenWrt"
		git clone -q "$OPENWRT_URL" "$OPENWRT"
	fi
fi
[ -d "$OPENWRT/.git" ] || die "not an OpenWrt git checkout: $OPENWRT"
git -C "$OPENWRT" cat-file -e "$OPENWRT_COMMIT^{commit}" 2>/dev/null ||
	git -C "$OPENWRT" fetch -q origin "$OPENWRT_COMMIT" ||
	die "OpenWrt commit $OPENWRT_COMMIT not found in $OPENWRT"
[ -z "$(git -C "$OPENWRT" status --porcelain --untracked-files=no)" ] ||
	die "OpenWrt checkout has uncommitted changes: $OPENWRT"

TREE=$WORK/openwrt-build
echo "Preparing a clean OpenWrt tree at $TREE"
rm -rf "$TREE"
mkdir -p "$TREE"
git -C "$OPENWRT" archive "$OPENWRT_COMMIT" | tar -x -C "$TREE"
# An exported tree has no git history, so OpenWrt would call its revision
# "unknown", which its package format rejects. Record the pinned revision.
echo r39455-b46cd5b9d4 > "$TREE/version"
# Keep the download cache between builds; every download is hash-checked by OpenWrt.
mkdir -p "$DL/openwrt"
ln -s "$DL/openwrt" "$TREE/dl"

echo "Applying the Mujina changes to OpenWrt"
cd "$TREE"
patch -p1 -s < "$HERE/openwrt/openwrt-tree.patch"
cp "$HERE/openwrt/patches-linux/"*.patch target/linux/zynq/patches-6.18/
# Apply the Debian security backports after OpenWrt's existing BusyBox patches.
cp "$HERE"/openwrt/patches-busybox/*.patch package/utils/busybox/patches/
mkdir -p package/boot/uboot-zynq/patches
cp "$HERE/openwrt/patches-uboot/"*.patch package/boot/uboot-zynq/patches/
cp "$HERE/openwrt/files-uboot/uEnv-mujina.txt" package/boot/uboot-zynq/files/uEnv-mujina.txt
cp "$HERE/openwrt/openwrt.config" .config
make defconfig >/dev/null

# Fail if configuration resolution changes any of the explicit release choices.
for option in SIGNED_PACKAGES SIGN_EACH_PACKAGE SIGN_FIRMWARE PACKAGE_nand-utils PACKAGE_ubi-utils; do
	if grep -Eq "^CONFIG_$option=[ym]$" .config; then
		die "OpenWrt unexpectedly enabled CONFIG_$option"
	fi
done
grep -Fxq 'CONFIG_KERNEL_BUILD_USER="builder"' .config || die "unexpected kernel build user"
grep -Fxq 'CONFIG_KERNEL_BUILD_DOMAIN="buildhost"' .config || die "unexpected kernel build host"

# --- OpenWrt toolchain ---------------------------------------------------
# Build the host tools and cross toolchain first; the guard is compiled with it.
echo "Building the OpenWrt host tools and toolchain"
make -j"$JOBS" tools/install toolchain/install </dev/null || {
	echo "OpenWrt toolchain build failed; retrying with one job and full output" >&2
	make -j1 V=s tools/install toolchain/install </dev/null
}
OWRT_TC=$TREE/staging_dir/toolchain-arm_cortex-a9+neon_gcc-15.3.0_musl_eabi/bin/arm-openwrt-linux-muslgnueabi
[ -x "$OWRT_TC-gcc" ] || die "OpenWrt toolchain not found: $OWRT_TC-gcc"

# --- Boot partition files ------------------------------------------------
# No FPGA bitstream is included.
mkdir -p "$TREE/mujina-boot"
cp "$HERE/boot/README.txt" "$HERE/boot/mujina.env" "$TREE/mujina-boot/"

# --- Miner program -------------------------------------------------------
echo "Building mujina-minerd for $TARGET"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=armv7l-linux-musleabihf-gcc
export CC_armv7_unknown_linux_musleabihf=armv7l-linux-musleabihf-gcc
# Replace local build folders in the binary with neutral names.
CARGO_HOME_DIR=${CARGO_HOME:-$HOME/.cargo}
[ ! -d "$CARGO_HOME_DIR" ] || CARGO_HOME_DIR=$(cd "$CARGO_HOME_DIR" && pwd)
RUST_SYSROOT=$(rustc --print sysroot)
RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$RUST_SYSROOT=/rust --remap-path-prefix=$CARGO_HOME_DIR=/cargo --remap-path-prefix=$REPO=/src --remap-path-prefix=$WORK=/build"
C_PREFIX_FLAGS="-ffile-prefix-map=$CARGO_HOME_DIR=/cargo -ffile-prefix-map=$REPO=/src -ffile-prefix-map=$WORK=/build"
export RUSTFLAGS
export CFLAGS_armv7_unknown_linux_musleabihf="${CFLAGS_armv7_unknown_linux_musleabihf:-} $C_PREFIX_FLAGS"
export CXXFLAGS_armv7_unknown_linux_musleabihf="${CXXFLAGS_armv7_unknown_linux_musleabihf:-} $C_PREFIX_FLAGS"
(cd "$REPO" && CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo build --release --locked -j 2 --target "$TARGET" --bin mujina-minerd \
	--target-dir "$WORK/cargo-target")
BIN=$WORK/cargo-target/$TARGET/release/mujina-minerd
[ -f "$BIN" ] || die "mujina-minerd was not built"
armv7l-linux-musleabihf-strip -o "$WORK/mujina-minerd" "$BIN"

# --- Guard program -------------------------------------------------------
# Built with the OpenWrt GCC 15.3.0 toolchain and checked against the pinned hash.
echo "Building mujina-s9-guard with the OpenWrt toolchain"
rm -rf "$WORK/guard"
mkdir -p "$WORK/guard"
cp "$CONTRIB/guard/Makefile" "$CONTRIB/guard/mujina-s9-guard.c" "$WORK/guard/"
STAGING_DIR=$TREE/staging_dir make -C "$WORK/guard" arm CROSS="$OWRT_TC-gcc -ffile-prefix-map=$WORK=/build"
"$OWRT_TC-strip" "$WORK/guard/mujina-s9-guard.arm"
(cd "$WORK/guard" && sha256sum -c "$CONTRIB/guard/mujina-s9-guard.arm.sha256") ||
	die "mujina-s9-guard differs from contrib/antminer-s9/guard/mujina-s9-guard.arm.sha256"

# --- Root filesystem overlay --------------------------------------------
echo "Adding the Mujina files to the root filesystem"
mkdir -p "$TREE/files"
(cd "$HERE/rootfs" && find . -type f) | while read -r f; do
	mkdir -p "$TREE/files/$(dirname "$f")"
	cp "$HERE/rootfs/$f" "$TREE/files/$f"
done
mkdir -p "$TREE/files/usr/bin" "$TREE/files/usr/sbin"
install -m 0755 "$WORK/mujina-minerd" "$TREE/files/usr/bin/mujina-minerd"
install -m 0755 "$WORK/guard/mujina-s9-guard.arm" "$TREE/files/usr/bin/mujina-s9-guard"
echo "Building mujina-s9-keys for $TARGET"
mkdir -p "$WORK/ssh-keys"
cp "$CONTRIB/ssh-keys/Makefile" "$CONTRIB/ssh-keys/keys.h" "$CONTRIB/ssh-keys/"*.c "$WORK/ssh-keys/"
make -C "$WORK/ssh-keys" arm CROSS="armv7l-linux-musleabihf-gcc -ffile-prefix-map=$WORK=/build"
armv7l-linux-musleabihf-strip "$WORK/ssh-keys/mujina-s9-keys.arm"
# Match the tested release by also removing compiler identification.
armv7l-linux-musleabihf-objcopy -R .comment "$WORK/ssh-keys/mujina-s9-keys.arm"
install -m 0755 "$WORK/ssh-keys/mujina-s9-keys.arm" "$TREE/files/usr/bin/mujina-s9-keys"
install -m 0755 "$CONTRIB/pin-mac.sh" "$TREE/files/usr/sbin/pin-mac.sh"
# Git does not preserve this private configuration file's mode.
chmod 0600 "$TREE/files/etc/config/dropbear" "$TREE/files/etc/mujina-default-root-hash"
install -m 0755 "$CONTRIB/install-nand.sh" "$TREE/files/usr/sbin/install-nand.sh"
mkdir -p "$TREE/files/usr/share/licenses/mujina-s9"
install -m 0644 "$REPO/NOTICE" "$REPO/LICENSE" "$TREE/files/usr/share/licenses/mujina-s9/"
chmod 0700 "$TREE/files/usr/share/licenses" "$TREE/files/usr/share/licenses/mujina-s9"
ln -sf install-nand.sh "$TREE/files/usr/sbin/mujina-install-nand"

# --- OpenWrt build -------------------------------------------------------
echo "Building OpenWrt (this takes a while)"
# Close standard input so an unexpected configuration question fails immediately.
cd "$TREE"
make -j"$JOBS" </dev/null || {
	echo "OpenWrt build failed; retrying with one job and full output" >&2
	make -j1 V=s </dev/null
}
IMG=$(find "$TREE/bin/targets/zynq/generic" -maxdepth 1 -name "*antminer-s9*sdcard.img.gz" | sort | head -n 1)
[ -n "$IMG" ] || die "OpenWrt did not produce the S9 SD card image"
# Signing is disabled, so fail if OpenWrt still generated a package-signing key.
sh "$HERE/check-build-keys.sh" "$TREE" || die "OpenWrt generated a package-signing key"

# --- NAND boot stage -----------------------------------------------------
# Build boot.bin and u-boot.img for NAND from the U-Boot archive OpenWrt downloaded.
echo "Building the NAND boot stage (U-Boot)"
rm -rf "$WORK/nand-uboot" "$WORK/nand-boot"
JOBS=$JOBS sh "$CONTRIB/u-boot/build-nand-uboot.sh" "$DL/openwrt/u-boot-2026.04.tar.bz2" 	"$WORK/nand-boot" "$WORK/nand-uboot" || die "NAND boot stage build failed"
gzip -dc "$IMG" > "$OUT.partial"
# Overwrite the start of any old overlay left on a reused SD card.
# OpenWrt creates its overlay at the next 64 KiB boundary after SquashFS.
dd if=/dev/zero bs=1M count=1 >> "$OUT.partial" 2>/dev/null
chmod 600 "$OUT.partial"
mv "$OUT.partial" "$OUT"

echo "Image: $OUT ($(wc -c < "$OUT") bytes)"
sha256sum "$OUT"
echo "No FPGA bitstream is included. Without system.bit.gz on the boot partition, mujina-minerd does not start."
echo "miner program: $(sha256sum "$WORK/mujina-minerd" | cut -d' ' -f1)"
echo "guard program: $(sha256sum "$WORK/guard/mujina-s9-guard.arm" | cut -d' ' -f1)"
echo "NAND boot stage: $WORK/nand-boot (boot.bin and u-boot.img)"
