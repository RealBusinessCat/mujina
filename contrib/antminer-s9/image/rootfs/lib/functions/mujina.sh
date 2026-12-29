# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
# Shared helpers for the mujina-s9 init scripts.
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 RealBusinessCat and Mujina contributors
MUJINA_BOOT=/boot
MUJINA_BOOT_DEV=/dev/mmcblk0p1

# Mount the FAT32 BOOT partition of the SD card at /boot (idempotent).
mujina_mount_boot() {
	mkdir -p "$MUJINA_BOOT"
	# NAND boots use only /boot in the writable NAND filesystem, even if
	# an SD card is inserted.
	local arg=""
	for arg in $(cat /proc/cmdline); do
		case "$arg" in
			ubi.mtd=*|root=ubi*|root=/dev/mtdblock*) return 0 ;;
		esac
	done
	grep -q " $MUJINA_BOOT " /proc/mounts && return 0
	local i=0
	while [ "$i" -lt 15 ]; do
		if [ -b "$MUJINA_BOOT_DEV" ]; then
			modprobe vfat >/dev/null 2>&1 || true
			# FAT has no per-file permissions: make files 0600 and directories 0700.
			# The miner services run as root and can still read and write /boot.
			mount -t vfat -o rw,noatime,flush,fmask=0177,dmask=0077 "$MUJINA_BOOT_DEV" "$MUJINA_BOOT" 2>/dev/null && return 0
		fi
		i=$((i + 1))
		sleep 1
	done
	logger -t mujina "cannot mount $MUJINA_BOOT_DEV at $MUJINA_BOOT"
	return 1
}

# Was the s9io bitstream programmed by U-Boot? (ok / failed / notloaded / unknown)
mujina_fpga_status() {
	local s
	s="$(sed -n 's/.*mujina\.fpga=\([a-z]*\).*/\1/p' /proc/cmdline)"
	printf '%s\n' "${s:-unknown}"
}
