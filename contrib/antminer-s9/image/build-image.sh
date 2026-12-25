#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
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
#
# The miner program is built from this checkout. The image is built
# without an FPGA bitstream: it needs system.bit.gz on the boot
# partition, which is not included. Without it the miner program does
# not start. See README.md.

set -eu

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

# System tools such as mkfs.fat live in sbin, which is not always on PATH.
PATH=$PATH:/usr/local/sbin:/usr/sbin:/sbin
export PATH

die() { echo "build-image.sh: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
	case "$1" in
		--work) [ $# -ge 2 ] || die "--work needs a folder"; WORK=$2; shift 2 ;;
		--openwrt) [ $# -ge 2 ] || die "--openwrt needs a folder"; OPENWRT=$2; shift 2 ;;
		--jobs) [ $# -ge 2 ] || die "--jobs needs a number"; JOBS=$2; shift 2 ;;
		--out) [ $# -ge 2 ] || die "--out needs a file"; OUT=$2; shift 2 ;;
		-h|--help) sed -n '4,15p' "$0"; exit 0 ;;
		*) die "unknown option: $1" ;;
	esac
done

for tool in git make gcc g++ sha256sum patch gzip mcopy mdir mkfs.fat unzip \
	cargo rustc armv7l-linux-musleabihf-gcc armv7l-linux-musleabihf-strip; do
	command -v "$tool" >/dev/null 2>&1 || die "missing tool: $tool (see README.md, Requirements)"
done

mkdir -p "$WORK"
WORK=$(cd "$WORK" && pwd)
case "$WORK/" in
	"$REPO/"*) die "--work must be outside the repository: $WORK" ;;
esac
[ -n "$OUT" ] || OUT=$WORK/mujina-s9-sdcard.img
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
[ -d "$DL/openwrt" ] && ln -s "$DL/openwrt" "$TREE/dl"
mkdir -p "$DL/openwrt"

echo "Applying the Mujina changes to OpenWrt"
cd "$TREE"
patch -p1 -s < "$HERE/openwrt/openwrt-tree.patch"
cp "$HERE/openwrt/patches-linux/"*.patch target/linux/zynq/patches-6.18/
mkdir -p package/boot/uboot-zynq/patches
cp "$HERE/openwrt/patches-uboot/"*.patch package/boot/uboot-zynq/patches/
cp "$HERE/openwrt/files-uboot/uEnv-mujina.txt" package/boot/uboot-zynq/files/uEnv-mujina.txt
cp "$HERE/openwrt/openwrt.config" .config
make defconfig >/dev/null

# --- Boot partition files ------------------------------------------------
# No FPGA bitstream is included.
mkdir -p "$TREE/mujina-boot"
cp "$HERE/boot/README.txt" "$HERE/boot/mujina.env" "$TREE/mujina-boot/"

# --- Miner program -------------------------------------------------------
echo "Building mujina-minerd for $TARGET"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=armv7l-linux-musleabihf-gcc
export CC_armv7_unknown_linux_musleabihf=armv7l-linux-musleabihf-gcc
(cd "$REPO" && cargo build --release --locked -j 2 --target "$TARGET" --bin mujina-minerd \
	--target-dir "$WORK/cargo-target")
BIN=$WORK/cargo-target/$TARGET/release/mujina-minerd
[ -f "$BIN" ] || die "mujina-minerd was not built"
armv7l-linux-musleabihf-strip -o "$WORK/mujina-minerd" "$BIN"

# --- Root filesystem overlay --------------------------------------------
echo "Adding the Mujina files to the root filesystem"
mkdir -p "$TREE/files"
(cd "$HERE/rootfs" && find . -type f) | while read -r f; do
	mkdir -p "$TREE/files/$(dirname "$f")"
	cp "$HERE/rootfs/$f" "$TREE/files/$f"
done
mkdir -p "$TREE/files/usr/bin" "$TREE/files/usr/sbin"
install -m 0755 "$WORK/mujina-minerd" "$TREE/files/usr/bin/mujina-minerd"
install -m 0755 "$CONTRIB/pin-mac.sh" "$TREE/files/usr/sbin/pin-mac.sh"
install -m 0755 "$CONTRIB/install-nand.sh" "$TREE/files/usr/sbin/install-nand.sh"

# --- OpenWrt build -------------------------------------------------------
echo "Building OpenWrt (this takes a while)"
cd "$TREE"
make -j"$JOBS" || {
	echo "OpenWrt build failed; retrying with one job and full output" >&2
	make -j1 V=s
}
IMG=$(find "$TREE/bin/targets/zynq/generic" -maxdepth 1 -name "*antminer-s9*sdcard.img.gz" | sort | head -n 1)
[ -n "$IMG" ] || die "OpenWrt did not produce the S9 SD card image"
gzip -dc "$IMG" > "$OUT.partial"
mv "$OUT.partial" "$OUT"

echo "Image: $OUT ($(wc -c < "$OUT") bytes)"
sha256sum "$OUT"
echo "No FPGA bitstream is included. Without system.bit.gz on the boot partition, mujina-minerd does not start."
echo "miner program: $(sha256sum "$WORK/mujina-minerd" | cut -d' ' -f1)"
