#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 RealBusinessCat and Mujina contributors
#
# build-nand-uboot.sh: build the NAND boot stage (boot.bin and u-boot.img)
# from U-Boot v2026.04, antminer-s9-nand-boot.patch and nand-boot.config.
#
# Usage: sh contrib/antminer-s9/u-boot/build-nand-uboot.sh U_BOOT_TARBALL OUTDIR WORKDIR
#
# U_BOOT_TARBALL is u-boot-2026.04.tar.bz2 (the archive OpenWrt downloads).
# The released stage was built with Debian's arm-linux-gnueabihf cross compiler
# (gcc 14.2.0-19, binutils 2.44), so this script requires exactly that compiler.
# The build fails if the resolved configuration differs from nand-boot.full.config
# or the outputs differ from nand-boot.sha256.
set -eu

die() { echo "build-nand-uboot.sh: $*" >&2; exit 1; }
[ $# -eq 3 ] || die "usage: build-nand-uboot.sh U_BOOT_TARBALL OUTDIR WORKDIR"
TARBALL=$1
OUTDIR=$2
WORKDIR=$3
HERE=$(cd "$(dirname "$0")" && pwd)
[ -f "$TARBALL" ] || die "missing U-Boot archive: $TARBALL"
[ ! -e "$WORKDIR" ] || die "work folder already exists: $WORKDIR"

# Fixed locale, time zone, identity and timestamp (U-Boot uses SOURCE_DATE_EPOCH
# for U_BOOT_DATE and U_BOOT_TIME).
umask 022
export LC_ALL=C LANG=C TZ=UTC
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-1797441308}
export KBUILD_BUILD_USER=builder KBUILD_BUILD_HOST=buildhost
unset CFLAGS CPPFLAGS LDFLAGS KCFLAGS

CROSS=arm-linux-gnueabihf-
[ "$(${CROSS}gcc --version | head -n 1)" = "arm-linux-gnueabihf-gcc (Debian 14.2.0-19) 14.2.0" ] ||
	die "need Debian gcc-arm-linux-gnueabihf 14.2.0-19"
[ "$(${CROSS}ld --version | head -n 1)" = "GNU ld (GNU Binutils for Debian) 2.44" ] ||
	die "need Debian binutils-arm-linux-gnueabihf 2.44"

mkdir -p "$WORKDIR" "$OUTDIR"
WORKDIR=$(cd "$WORKDIR" && pwd)
OUTDIR=$(cd "$OUTDIR" && pwd)
tar -xjf "$TARBALL" -C "$WORKDIR"
SRC=$WORKDIR/u-boot-2026.04
OBJ=$WORKDIR/out
[ -d "$SRC" ] || die "unexpected archive layout: $TARBALL"
# An empty .scmversion stops U-Boot from adding a version suffix from any
# git repository that happens to contain the work folder.
: > "$SRC/.scmversion"
patch -d "$SRC" -p1 -s < "$HERE/antminer-s9-nand-boot.patch"

cd "$SRC"
make -s O="$OBJ" ARCH=arm CROSS_COMPILE=$CROSS bitmain_antminer_s9_defconfig
scripts/kconfig/merge_config.sh -m -O "$OBJ" "$OBJ/.config" "$HERE/nand-boot.config" >/dev/null
make -s O="$OBJ" ARCH=arm CROSS_COMPILE=$CROSS olddefconfig </dev/null
diff -u "$HERE/nand-boot.full.config" "$OBJ/.config" || die "resolved configuration differs from nand-boot.full.config"
make -s O="$OBJ" ARCH=arm CROSS_COMPILE=$CROSS -j"${JOBS:-4}" spl/boot.bin u-boot.img </dev/null

cp "$OBJ/spl/boot.bin" "$OBJ/u-boot.img" "$OUTDIR/"
cd "$OUTDIR"
sha256sum -c "$HERE/nand-boot.sha256" || die "NAND boot stage hashes differ from nand-boot.sha256"
echo "NAND boot stage: $OUTDIR"
