#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 RealBusinessCat and Mujina contributors
#
# check-build-keys.sh: fail if an OpenWrt build tree contains a package-signing key.
# The release build disables package signing, so OpenWrt must not generate
# private-key.pem, public-key.pem or the usign key-build files.
#
# Usage: sh contrib/antminer-s9/image/check-build-keys.sh OPENWRT_TREE
set -eu

if [ $# -ne 1 ] || [ ! -d "$1" ]; then
	echo "usage: check-build-keys.sh OPENWRT_TREE" >&2
	exit 2
fi

found=0
for name in private-key.pem public-key.pem key-build key-build.pub key-build.ucert; do
	if [ -e "$1/$name" ] || [ -L "$1/$name" ]; then
		echo "check-build-keys.sh: unexpected package-signing key: $name" >&2
		found=1
	fi
done
[ "$found" -eq 0 ] || exit 1
echo "No package-signing keys were generated."
