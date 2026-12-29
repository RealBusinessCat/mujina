#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# install-nand.sh: permanent microSD-to-NAND installer for Mujina on the
# Antminer S9 (Zynq-7010 control board).
#
# Run this script ON THE MINER after booting from a NAND-capable Mujina
# microSD image (jumper JP4 in the SD position). It never runs on a live
# NAND rootfs.
#
# Safety sequence (all checks run before any NAND block is erased):
#   1. Verify Antminer S9 / Zynq-7010 hardware and microSD boot source.
#   2. Verify required mtd-utils (flash_erase, nandwrite, nanddump) and
#      sha256sum are installed.
#   3. Parse /proc/mtd dynamically and verify every target partition exists
#      and that each payload fits its usable space (bad and BBT blocks
#      excluded) and, for the default map, the lengths U-Boot reads.
#   4. Verify SHA-256 checksums of every payload file against SHA256SUMS.
#   5. Check the backup directory and its free space, then ask for YES.
#   6. Back up every NAND partition in /proc/mtd (plus /boot/mac-address.txt
#      and /boot/mujina.env if present) with SHA256SUMS and a restore map,
#      stopping on any uncorrectable ECC read.
#   7. Print how to copy the backup off and check it, then ask for ERASE.
#   8. On a default install, first erase all other NAND partitions (including
#      u-boot-env and any separate settings partitions), then erase and flash each partition (flash_erase + nandwrite -p), then
#      read back and verify SHA-256 unless --no-verify is passed. Any
#      erase error or uncorrectable ECC read stops the install.

set -eu
umask 022
LC_ALL=C
export LC_ALL

PROG=install-nand.sh

# System paths (MUJINA_NAND_* overrides exist strictly for off-rig tests).
PROC_MTD=${MUJINA_NAND_PROC_MTD:-/proc/mtd}
PROC_CMDLINE=${MUJINA_NAND_PROC_CMDLINE:-/proc/cmdline}
PROC_MOUNTS=${MUJINA_NAND_PROC_MOUNTS:-/proc/mounts}
DT_COMPAT=${MUJINA_NAND_DT_COMPAT:-/proc/device-tree/compatible}
DEV_DIR=${MUJINA_NAND_DEV_DIR:-/dev}
SYSFS_MTD_DIR=${MUJINA_NAND_SYSFS_MTD:-/sys/class/mtd}
SYSFS_UBI_DIR=${MUJINA_NAND_SYSFS_UBI:-/sys/class/ubi}
KEY_FALLBACK=${MUJINA_NAND_KEY_FALLBACK:-/etc/dropbear/authorized_keys}
SETUP_TOOL=${MUJINA_NAND_KEYS_TOOL:-/usr/bin/mujina-s9-keys}
DEFAULT_HASH_FILE=${MUJINA_NAND_DEFAULT_HASH:-/etc/mujina-default-root-hash}
SHADOW_FILE=${MUJINA_NAND_SHADOW:-/etc/shadow}

# Defaults.
PAYLOAD_DIR=/boot/nand
CHECKSUMS_FILE=""
MAP_FILE=""
BOOT_DIR=/boot
BACKUP_DIR=""
DRY_RUN=0
ASSUME_YES=0
SKIP_BACKUP=0
NO_VERIFY=0
ALLOW_WEAK_ECC=0

# Default Mujina S9 NAND partition-to-payload mapping (matching the OpenWrt
# Antminer S9 build recipe payloads). Override with --map <file> if your
# board DTB uses different partition names or payload filenames.
DEFAULT_MAP='boot:boot.bin
uboot:u-boot.img
fpga:system.bit.gz
kernel:fit.itb
rootfs:rootfs.ubi'

# Mujina's U-Boot reads fixed lengths from NAND (mujina_fpga_nand and
# nandboot in u-boot/antminer-s9-nand-boot.patch): 2 MiB from the fpga
# partition and 8 MiB from the kernel partition. A longer payload would
# flash and verify but not boot, so the default map refuses it.
UBOOT_READ_LIMITS='fpga:2097152
kernel:8388608'

TMPDIR_WORK=""

# Progress through the destructive step, for the failure message.
FLASH_DONE=""

cleanup() {
	if [ -n "$TMPDIR_WORK" ] && [ -d "$TMPDIR_WORK" ]; then
		rm -rf "$TMPDIR_WORK"
	fi
}
trap cleanup EXIT INT TERM

usage() {
	cat <<EOF
Usage:
  $PROG [options]

Permanent microSD-to-NAND installer for Mujina on the Antminer S9.
Must be run on the miner while booted from microSD (JP4 in SD position).

Options:
  --payload-dir <dir>   Directory with NAND payloads and SHA256SUMS
                        (default: /boot/nand).
  --checksums <file>    SHA-256 manifest file
                        (default: <payload-dir>/SHA256SUMS).
  --map <file>          Partition map ('<mtd-name>:<filename>' per line;
                        '#' comments and blank lines allowed). Default map:
                          boot:boot.bin
                          uboot:u-boot.img
                          fpga:system.bit.gz
                          kernel:fit.itb
                          rootfs:rootfs.ubi
                        The default install erases all other NAND
                        partitions. --map writes only the listed
                        partitions, which allows restoring a backup.
  --boot-dir <dir>      Mounted SD BOOT partition for default backups and
                        preserving mac-address.txt / mujina.env
                        (default: /boot).
  --backup-dir <dir>    Directory for pre-flash NAND backups; it must not
                        exist yet, but its parent must
                        (default: <boot-dir>/nand-backup-<YYYYMMDD-HHMMSS>).
  --skip-backup         Skip pre-flash nanddump backup (not recommended).
                        There is then no second (ERASE) confirmation.
  --no-verify           Skip post-write nanddump readback verification.
  --allow-weak-ecc      Allow flashing even if kernel reports <4-bit NAND ECC.
  --dry-run             Run all checks and print the exact flash plan
                        without writing backups or modifying NAND.
  --yes                 Skip both confirmation prompts (YES before the
                        backup, ERASE after it). Every check still runs.
  -h, --help            Show this help message.
EOF
}

die() {
	printf '%s: error: %s\n' "$PROG" "$*" >&2
	exit 1
}

warn() {
	printf '%s: warning: %s\n' "$PROG" "$*" >&2
}

info() {
	printf '%s: %s\n' "$PROG" "$*"
}

# Reject empty paths, leading '-' (option injection), and control characters.
check_safe_path() {
	label=$1
	val=$2
	[ -n "$val" ] || die "$label must not be empty"
	case "$val" in
		-*) die "$label must not start with '-': $val" ;;
	esac
	# Reject ASCII control chars (including newline, CR, tab, ESC).
	cleaned=$(printf '%s' "$val" | tr -d '\001-\037\177')
	if [ "$cleaned" != "$val" ]; then
		die "$label contains control characters"
	fi
}

check_regular_file() {
	label=$1
	path=$2
	check_safe_path "$label" "$path"
	if [ -L "$path" ]; then
		die "$label is a symlink (refusing to follow): $path"
	fi
	if [ ! -f "$path" ] || [ ! -r "$path" ]; then
		die "$label does not exist or is not a readable regular file: $path"
	fi
}

check_safe_dir() {
	label=$1
	path=$2
	check_safe_path "$label" "$path"
	if [ -L "$path" ]; then
		die "$label is a symlink (refusing to follow): $path"
	fi
	if [ ! -d "$path" ]; then
		die "$label is not a directory: $path"
	fi
}

validate_part_name() {
	name=$1
	case "$name" in
		""|*[!A-Za-z0-9._-]*)
			die "invalid MTD partition name: $name"
			;;
	esac
}

validate_filename() {
	fname=$1
	case "$fname" in
		""|.|..|*/*|*[!A-Za-z0-9._-]*)
			die "invalid payload filename (must be a safe basename): $fname"
			;;
	esac
}

validate_sha256_hex() {
	h=$1
	if ! printf '%s\n' "$h" | grep -qE '^[0-9a-f]{64}$'; then
		return 1
	fi
	return 0
}

file_size_bytes() {
	wc -c < "$1" | tr -d ' \t\r\n'
}

sha256_of_file() {
	sha256sum "$1" | awk '{print tolower($1)}'
}

# Parse CLI arguments.
parse_args() {
	while [ $# -gt 0 ]; do
		case "$1" in
			--payload-dir)
				[ $# -ge 2 ] || die "--payload-dir requires an argument"
				PAYLOAD_DIR=$2; shift 2 ;;
			--checksums)
				[ $# -ge 2 ] || die "--checksums requires an argument"
				CHECKSUMS_FILE=$2; shift 2 ;;
			--map)
				[ $# -ge 2 ] || die "--map requires an argument"
				MAP_FILE=$2; shift 2 ;;
			--boot-dir)
				[ $# -ge 2 ] || die "--boot-dir requires an argument"
				BOOT_DIR=$2; shift 2 ;;
			--backup-dir)
				[ $# -ge 2 ] || die "--backup-dir requires an argument"
				BACKUP_DIR=$2; shift 2 ;;
			--skip-backup)
				SKIP_BACKUP=1; shift ;;
			--no-verify)
				NO_VERIFY=1; shift ;;
			--allow-weak-ecc)
				ALLOW_WEAK_ECC=1; shift ;;
			--dry-run)
				DRY_RUN=1; shift ;;
			--yes)
				ASSUME_YES=1; shift ;;
			-h|--help)
				usage; exit 0 ;;
			*)
				die "unknown argument: $1 (see --help)" ;;
		esac
	done

	check_safe_path "payload directory" "$PAYLOAD_DIR"
	check_safe_path "boot directory" "$BOOT_DIR"
	check_safe_path "PROC_MTD" "$PROC_MTD"
	check_safe_path "PROC_CMDLINE" "$PROC_CMDLINE"
	check_safe_path "PROC_MOUNTS" "$PROC_MOUNTS"
	check_safe_path "DT_COMPAT" "$DT_COMPAT"
	check_safe_path "DEV_DIR" "$DEV_DIR"

	if [ -z "$CHECKSUMS_FILE" ]; then
		CHECKSUMS_FILE="$PAYLOAD_DIR/SHA256SUMS"
	fi
	check_safe_path "checksums file" "$CHECKSUMS_FILE"

	if [ -n "$MAP_FILE" ]; then
		check_safe_path "partition map file" "$MAP_FILE"
	fi

	if [ -z "$BACKUP_DIR" ]; then
		ts=$(date +%Y%m%d-%H%M%S)
		BACKUP_DIR="$BOOT_DIR/nand-backup-$ts"
	fi
	check_safe_path "backup directory" "$BACKUP_DIR"
}

# Step 1: Verify Antminer S9 / Zynq-7010 hardware and microSD boot source.
check_hardware_and_boot_source() {
	if [ ! -r "$DT_COMPAT" ]; then
		die "cannot read device-tree compatible string ($DT_COMPAT); refusing to run on unknown hardware"
	fi
	compat_list=$(tr '\0' '\n' < "$DT_COMPAT")
	if ! printf '%s\n' "$compat_list" | grep -qE '^(bitmain,antminer-s9|xlnx,zynq-7000)$'; then
		die "unsupported hardware (expected bitmain,antminer-s9 or xlnx,zynq-7000 in $DT_COMPAT)"
	fi

	if [ ! -r "$PROC_CMDLINE" ]; then
		die "cannot read kernel command line ($PROC_CMDLINE)"
	fi
	cmdline=$(cat "$PROC_CMDLINE")

	# Reject explicit NAND root bootargs.
	case " $cmdline " in
		*" root=ubi"*|*" root=/dev/mtdblock"*)
			die "kernel command line indicates NAND rootfs; boot from microSD (JP4 in SD position) before running $PROG"
			;;
	esac

	# Require microSD rootfs in kernel command line.
	if ! printf ' %s \n' "$cmdline" | grep -qE ' root=/dev/mmcblk0p[0-9]+ '; then
		die "system does not appear to be booted from microSD (expected root=/dev/mmcblk0pN in $PROC_CMDLINE)"
	fi

	# Double-check /proc/mounts to ensure '/' is not mounted on NAND / UBIFS.
	if [ ! -r "$PROC_MOUNTS" ]; then
		die "cannot read mount table ($PROC_MOUNTS)"
	fi
	root_mount=$(awk '$2 == "/" { print $1 " " $3 }' "$PROC_MOUNTS")
	if [ -z "$root_mount" ]; then
		die "could not determine root filesystem mount from $PROC_MOUNTS"
	fi
	if printf '%s\n' "$root_mount" | grep -qE '(^/dev/mtdblock|^ubi[0-9]| ubifs$| jffs2$)'; then
		die "root filesystem '/' is mounted on NAND ($root_mount); refusing to overwrite live NAND"
	fi
}

# Step 2: Verify required mtd-utils and checksum tools exist.
check_required_tools() {
	missing=""
	for cmd in sha256sum flash_erase nandwrite; do
		if ! command -v "$cmd" >/dev/null 2>&1; then
			missing="$missing $cmd"
		fi
	done
	if [ "$SKIP_BACKUP" -eq 0 ] || [ "$NO_VERIFY" -eq 0 ]; then
		if ! command -v nanddump >/dev/null 2>&1; then
			missing="$missing nanddump"
		fi
	fi
	if [ -n "$missing" ]; then
		die "missing required tool(s):$missing (install mtd-utils / nand-utils)"
	fi
}

# Step 3: Parse /proc/mtd dynamically into $TMPDIR_WORK/mtd.tsv.
# Format: <dev>\t<size_dec>\t<erasesize_dec>\t<name>
parse_proc_mtd() {
	if [ ! -r "$PROC_MTD" ]; then
		die "cannot read $PROC_MTD (is NAND enabled in the kernel device tree?)"
	fi

	mtd_tsv="$TMPDIR_WORK/mtd.tsv"
	: > "$mtd_tsv"
	count=0

	while IFS= read -r line; do
		case "$line" in
			""|dev:*) continue ;;
		esac
		if ! printf '%s\n' "$line" | grep -qE '^mtd[0-9]+: [0-9a-fA-F]+ [0-9a-fA-F]+ "[^"]+"$'; then
			die "malformed line in $PROC_MTD: $line"
		fi
		dev=$(printf '%s\n' "$line" | awk -F: '{print $1}')
		rest=$(printf '%s\n' "$line" | sed 's/^mtd[0-9]*: //')
		size_hex=$(printf '%s\n' "$rest" | awk '{print $1}')
		erase_hex=$(printf '%s\n' "$rest" | awk '{print $2}')
		name=$(printf '%s\n' "$rest" | sed -n 's/^[^"]*"\([^"]*\)"$/\1/p')

		validate_part_name "$name"
		size_dec=$((0x$size_hex))
		erase_dec=$((0x$erase_hex))
		if [ "$size_dec" -le 0 ] || [ "$erase_dec" -le 0 ]; then
			die "invalid zero size/erasesize for $dev ($name) in $PROC_MTD"
		fi

		# Reject duplicate partition names to avoid flashing the wrong MTD.
		if awk -F '\t' -v n="$name" '$4 == n { found=1 } END { exit !found }' "$mtd_tsv"; then
			die "duplicate MTD partition name '$name' in $PROC_MTD"
		fi

		printf '%s\t%s\t%s\t%s\n' "$dev" "$size_dec" "$erase_dec" "$name" >> "$mtd_tsv"
		count=$((count + 1))
	done < "$PROC_MTD"

	if [ "$count" -eq 0 ]; then
		die "no MTD partitions found in $PROC_MTD (the SD-only Mujina image disables &nfc0; boot a NAND-enabled SD image first)"
	fi
}

# Load SHA256SUMS into $TMPDIR_WORK/checksums.tsv (<filename>\t<sha256>).
load_checksums() {
	check_regular_file "checksums file" "$CHECKSUMS_FILE"
	sums_tsv="$TMPDIR_WORK/checksums.tsv"
	: > "$sums_tsv"

	while IFS= read -r raw; do
		# Strip optional trailing CR.
		line=$(printf '%s' "$raw" | tr -d '\r')
		case "$line" in
			""|\#*) continue ;;
		esac
		if ! printf '%s\n' "$line" | grep -qE '^[0-9a-fA-F]{64} [ \*][^[:space:]]+$'; then
			die "malformed entry in $CHECKSUMS_FILE: $line"
		fi
		hash=$(printf '%s\n' "$line" | awk '{print tolower($1)}')
		fname=$(printf '%s\n' "$line" | sed -E 's/^[0-9a-fA-F]{64} [ \*]//')
		# Normalize optional leading './' in sha256sum output.
		fname=${fname#./}
		validate_filename "$fname"
		validate_sha256_hex "$hash" || die "invalid SHA-256 hash in $CHECKSUMS_FILE"

		if awk -F '\t' -v f="$fname" '$1 == f { found=1 } END { exit !found }' "$sums_tsv"; then
			die "duplicate checksum entry for '$fname' in $CHECKSUMS_FILE"
		fi
		printf '%s\t%s\n' "$fname" "$hash" >> "$sums_tsv"
	done < "$CHECKSUMS_FILE"
}

# Step 4: Build & validate the flash plan ($TMPDIR_WORK/plan.tsv).
# Format: <mtd_dev>\t<part_name>\t<part_size>\t<erasesize>\t<filename>\t<payload_path>\t<payload_size>\t<sha256>
build_and_verify_plan() {
	check_safe_dir "payload directory" "$PAYLOAD_DIR"
	load_checksums

	map_src="$TMPDIR_WORK/map.txt"
	if [ -n "$MAP_FILE" ]; then
		check_regular_file "partition map file" "$MAP_FILE"
		cp "$MAP_FILE" "$map_src"
	else
		printf '%s\n' "$DEFAULT_MAP" > "$map_src"
	fi

	plan_tsv="$TMPDIR_WORK/plan.tsv"
	: > "$plan_tsv"
	plan_count=0

	while IFS= read -r raw; do
		line=$(printf '%s' "$raw" | tr -d '\r')
		case "$line" in
			""|\#*) continue ;;
		esac
		if ! printf '%s\n' "$line" | grep -qE '^[A-Za-z0-9._-]+:[A-Za-z0-9._-]+$'; then
			die "malformed partition map entry (expected '<mtd-name>:<filename>'): $line"
		fi
		part_name=${line%%:*}
		fname=${line#*:}
		validate_part_name "$part_name"
		validate_filename "$fname"

		# Reject duplicate target partitions in the map.
		if awk -F '\t' -v p="$part_name" '$2 == p { found=1 } END { exit !found }' "$plan_tsv"; then
			die "duplicate target partition '$part_name' in partition map"
		fi

		# Find partition in parsed /proc/mtd.
		mtd_row=$(awk -F '\t' -v p="$part_name" '$4 == p { print $1 "\t" $2 "\t" $3; exit }' "$TMPDIR_WORK/mtd.tsv")
		if [ -z "$mtd_row" ]; then
			avail=$(awk -F '\t' '{ printf "%s ", $4 }' "$TMPDIR_WORK/mtd.tsv")
			die "expected MTD partition '$part_name' not found in $PROC_MTD (available: ${avail% })"
		fi
		mtd_dev=$(printf '%s\n' "$mtd_row" | awk -F '\t' '{print $1}')
		part_size=$(printf '%s\n' "$mtd_row" | awk -F '\t' '{print $2}')
		erase_size=$(printf '%s\n' "$mtd_row" | awk -F '\t' '{print $3}')

		dev_path="$DEV_DIR/$mtd_dev"
		if [ "$DEV_DIR" = "/dev" ]; then
			[ -c "$dev_path" ] || die "MTD character device missing: $dev_path"
		else
			[ -e "$dev_path" ] || die "MTD device node missing: $dev_path"
		fi

		payload_path="$PAYLOAD_DIR/$fname"
		check_regular_file "payload '$fname'" "$payload_path"

		payload_size=$(file_size_bytes "$payload_path")
		if [ "$payload_size" -le 0 ]; then
			die "payload '$fname' is empty (0 bytes)"
		fi
		if [ "$payload_size" -gt "$part_size" ]; then
			die "payload '$fname' ($payload_size bytes) exceeds partition '$part_name' ($mtd_dev, $part_size bytes)"
		fi
		# nandwrite -p skips bad blocks and the kernel keeps the bad-block
		# table (BBT) blocks, so only the rest can hold the payload.
		usable=$(usable_bytes "$mtd_dev" "$part_size" "$erase_size")
		if [ "$payload_size" -gt "$usable" ]; then
			die "payload '$fname' ($payload_size bytes) exceeds the usable space of partition '$part_name' ($mtd_dev, $usable bytes after bad and BBT blocks)"
		fi
		# Restores (--map) write back stock dumps, which our U-Boot never reads.
		if [ -z "$MAP_FILE" ]; then
			limit=$(printf '%s\n' "$UBOOT_READ_LIMITS" | awk -F: -v p="$part_name" '$1 == p { print $2 }')
			if [ -n "$limit" ] && [ "$payload_size" -gt "$limit" ]; then
				die "payload '$fname' ($payload_size bytes) is longer than the $limit bytes U-Boot reads from '$part_name'; it would not boot"
			fi
		fi

		expected_sha=$(awk -F '\t' -v f="$fname" '$1 == f { print $2; exit }' "$TMPDIR_WORK/checksums.tsv")
		if [ -z "$expected_sha" ]; then
			die "no SHA-256 checksum found for '$fname' in $CHECKSUMS_FILE"
		fi

		actual_sha=$(sha256_of_file "$payload_path")
		if [ "$actual_sha" != "$expected_sha" ]; then
			die "SHA-256 mismatch for '$fname': expected $expected_sha, got $actual_sha"
		fi

		printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
			"$mtd_dev" "$part_name" "$part_size" "$erase_size" \
			"$fname" "$payload_path" "$payload_size" "$expected_sha" >> "$plan_tsv"
		plan_count=$((plan_count + 1))
	done < "$map_src"

	if [ "$plan_count" -eq 0 ]; then
		die "partition map produced zero partitions to flash"
	fi
	build_wipe_plan
}

build_wipe_plan() {
	wipe_tsv="$TMPDIR_WORK/wipe.tsv"
	: > "$wipe_tsv"
	[ -z "$MAP_FILE" ] || return 0

	awk -F '\t' '$4 == "u-boot-env" { found=1 } END { exit !found }' "$TMPDIR_WORK/mtd.tsv" ||
		die "expected MTD partition 'u-boot-env' not found; cannot guarantee a clean install"

	# An attached UBI device could write old data back after the erase.
	for ubi in "$SYSFS_UBI_DIR"/ubi[0-9]*; do
		[ ! -e "$ubi" ] || die "a UBI device is attached ($ubi); detach it before installing to NAND"
	done

	while IFS="$(printf '\t')" read -r mtd_dev part_size erase_size part_name; do
		if awk -F '\t' -v d="$mtd_dev" '$1 == d { found=1 } END { exit !found }' "$TMPDIR_WORK/plan.tsv"; then
			continue
		fi
		if [ "$DEV_DIR" = "/dev" ]; then
			[ -c "$DEV_DIR/$mtd_dev" ] || die "MTD character device missing: $DEV_DIR/$mtd_dev"
		else
			[ -e "$DEV_DIR/$mtd_dev" ] || die "MTD device node missing: $DEV_DIR/$mtd_dev"
		fi
		printf '%s\t%s\t%s\t%s\n' "$mtd_dev" "$part_size" "$erase_size" "$part_name" >> "$wipe_tsv"
	done < "$TMPDIR_WORK/mtd.tsv"
}

# Erase saved settings that the new installation will not rewrite.
wipe_saved_settings() {
	while IFS="$(printf '\t')" read -r mtd_dev part_size erase_size part_name; do
		dev_path="$DEV_DIR/$mtd_dev"
		bbt_blocks=$(read_sysfs_uint "$SYSFS_MTD_DIR/$mtd_dev/bbt_blocks")
		erase_count=$((part_size / erase_size - ${bbt_blocks:-0}))
		[ "$erase_count" -gt 0 ] || fail_flash "no usable eraseblocks on $dev_path ($part_name)"
		info "erasing saved settings on $dev_path ($part_name): $erase_count blocks ..."
		erase_log="$TMPDIR_WORK/erase-$mtd_dev.log"
		if ! flash_erase -q "$dev_path" 0 "$erase_count" </dev/null 2>"$erase_log" ||
			grep -qi 'error' "$erase_log"; then
			cat "$erase_log" >&2
			fail_flash "flash_erase failed on $dev_path ($part_name)"
		fi
		if [ "$NO_VERIFY" -eq 0 ]; then
			verify_log="$TMPDIR_WORK/verify-$mtd_dev.log"
			verify_status="$TMPDIR_WORK/verify-$mtd_dev.status"
			# Count bytes that are not erased (0xff), reading the whole stream.
			remaining=$(
				{
					if nanddump "$dev_path" </dev/null 2>"$verify_log"; then
						echo 0 > "$verify_status"
					else
						echo 1 > "$verify_status"
					fi
				} | tr -d '\377' | wc -c | tr -d ' '
			)
			if [ "$(cat "$verify_status" 2>/dev/null)" != "0" ] || [ "$remaining" != "0" ]; then
				cat "$verify_log" >&2
				fail_flash "erase verification failed on $dev_path ($part_name)"
			fi
			info "  verified $dev_path ($part_name) is erased"
		fi
		FLASH_DONE="$FLASH_DONE $mtd_dev"
	done < "$TMPDIR_WORK/wipe.tsv"
}

print_plan() {
	info "Hardware & microSD boot verified."
	info "All payload SHA-256 checksums verified."
	if [ "$SKIP_BACKUP" -eq 1 ]; then
		info "Pre-flash NAND backup: SKIPPED (--skip-backup)"
	else
		info "Pre-flash NAND backup: $BACKUP_DIR"
	fi
	if [ "$NO_VERIFY" -eq 1 ]; then
		info "Post-write readback verify: SKIPPED (--no-verify)"
	else
		info "Post-write readback verify: ENABLED"
	fi
	printf '\nPlanned NAND writes:\n'
	printf '  %-6s %-12s %10s  %-20s %10s  %s\n' "DEV" "PARTITION" "PART_BYTES" "PAYLOAD" "FILE_BYTES" "SHA256"
	while IFS="$(printf '\t')" read -r mtd_dev part_name part_size erase_size fname payload_path payload_size expected_sha; do
		printf '  %-6s %-12s %10s  %-20s %10s  %s\n' \
			"$mtd_dev" "$part_name" "$part_size" "$fname" "$payload_size" "$expected_sha"
	done < "$TMPDIR_WORK/plan.tsv"
	if [ -s "$TMPDIR_WORK/wipe.tsv" ]; then
		printf '\nPlanned NAND erasures (saved settings):\n'
		while IFS="$(printf '\t')" read -r mtd_dev part_size erase_size part_name; do
			printf '  %-6s %-12s %10s  erase only\n' "$mtd_dev" "$part_name" "$part_size"
		done < "$TMPDIR_WORK/wipe.tsv"
		printf 'Every partition listed for writing is also erased completely before it is written.\n'
	fi
	printf '\n'
}

# Step 5: check the backup target before the first prompt, so a bad
# --backup-dir stops the run before anyone types YES.
check_backup_target() {
	[ "$SKIP_BACKUP" -eq 0 ] || return 0

	if [ -L "$BACKUP_DIR" ]; then
		die "backup directory is a symlink: $BACKUP_DIR"
	fi
	if [ -e "$BACKUP_DIR" ]; then
		die "backup directory already exists (refusing to overwrite): $BACKUP_DIR"
	fi
	parent_dir=$(dirname "$BACKUP_DIR")
	check_safe_dir "backup parent directory" "$parent_dir"
	[ -w "$parent_dir" ] || die "backup parent directory is not writable: $parent_dir"

	# Every partition is backed up: sum their sizes, plus 1 MiB margin.
	total_bytes=$(awk -F '\t' '{ t += $2 } END { printf "%d\n", t + 1048576 }' "$TMPDIR_WORK/mtd.tsv")
	avail_kb=$(df -Pk "$parent_dir" | awk 'NR==2 { print $4 }')
	case "$avail_kb" in
		""|*[!0-9]*) die "could not determine free disk space on $parent_dir" ;;
	esac
	avail_bytes=$((avail_kb * 1024))
	need_mib=$(mib_up "$total_bytes")
	free_mib=$(mib_down "$avail_bytes")
	# Shown on every run, --dry-run included, so the space is known
	# before anyone types YES.
	info "NAND backup needs $need_mib MiB; $free_mib MiB free in $parent_dir."
	if [ "$avail_bytes" -lt "$total_bytes" ]; then
		die "not enough free space in $parent_dir for the NAND backup: it needs $need_mib MiB and $free_mib MiB are free. Pass --backup-dir on a partition with at least $need_mib MiB free. Use --skip-backup only if you already hold a full, checked NAND backup on another computer (see the guide)."
	fi
}

# Bytes as MiB with one decimal: rounded up for a size that is needed,
# down for free space, so the two never look equal when one is short.
mib_up() {
	awk -v b="$1" 'BEGIN { t = b * 10 / 1048576; r = int(t); if (r < t) r++; printf "%.1f", r / 10 }'
}
mib_down() {
	awk -v b="$1" 'BEGIN { printf "%.1f", int(b * 10 / 1048576) / 10 }'
}

confirm_flash() {
	if [ "$ASSUME_YES" -eq 1 ]; then
		return 0
	fi
	printf 'WARNING: This will erase and overwrite the Antminer S9 NAND partitions listed above.\n'
	printf 'Type YES to continue, or anything else to abort: '
	if ! IFS= read -r answer; then
		die "aborted (no interactive confirmation; pass --yes for non-interactive runs)"
	fi
	if [ "$answer" != "YES" ]; then
		die "aborted by user"
	fi
}

# Step 6: back up every NAND partition (not only the ones being written,
# so u-boot-env is kept too), with a SHA256SUMS manifest and a restore map.
# nanddump exits 0 even when it hits uncorrectable ECC errors, so each
# dump's messages and ECC counter are checked, and any uncorrectable read
# stops the install before anything is erased (CWE-252, CWE-354).
backup_nand() {
	BACKUP_UNCORRECTABLE=0
	BACKUP_CORRECTED=0
	if [ "$SKIP_BACKUP" -eq 1 ]; then
		warn "skipping pre-flash NAND backup (--skip-backup)"
		return 0
	fi

	mkdir -m 0755 "$BACKUP_DIR" || die "failed to create backup directory: $BACKUP_DIR"
	restore_map="$BACKUP_DIR/RESTORE-MAP.txt"
	{
		printf '# Restore map: <partition>:<file> for install-nand.sh --map.\n'
		printf '# Each file is a nanddump of the partition named above it.\n'
		printf '# Check it against proc-mtd.txt before restoring.\n'
	} > "$restore_map"

	info "backing up all NAND partitions to $BACKUP_DIR ..."
	while IFS="$(printf '\t')" read -r mtd_dev part_size _erase part_name; do
		out_name="${mtd_dev}-${part_name}.bin"
		log="$BACKUP_DIR/nanddump-${mtd_dev}.log"
		info "  nanddump $DEV_DIR/$mtd_dev -> $BACKUP_DIR/$out_name"
		before=$(read_sysfs_uint "$SYSFS_MTD_DIR/$mtd_dev/ecc_failures")
		if ! nanddump -f "$BACKUP_DIR/$out_name" "$DEV_DIR/$mtd_dev" </dev/null 2>"$log"; then
			cat "$log" >&2
			die "nanddump failed for $mtd_dev ($part_name)"
		fi
		bad=$(count_uncorrectable "$mtd_dev" "$before" "$log")
		fixed=$(grep -ci 'corrected bitflip' "$log" || true)
		if [ "$bad" -gt 0 ]; then
			warn "$mtd_dev ($part_name): $bad uncorrectable ECC read(s) during backup (see $log)"
		fi
		BACKUP_UNCORRECTABLE=$((BACKUP_UNCORRECTABLE + bad))
		BACKUP_CORRECTED=$((BACKUP_CORRECTED + fixed))
		printf '# %s, %s bytes\n%s:%s\n' "$mtd_dev" "$part_size" "$part_name" "$out_name" >> "$restore_map"
	done < "$TMPDIR_WORK/mtd.tsv"

	cp "$PROC_MTD" "$BACKUP_DIR/proc-mtd.txt"

	# Preserve existing SD card MAC and miner config if present as regular files.
	if [ -d "$BOOT_DIR" ] && [ ! -L "$BOOT_DIR" ]; then
		for cfg in mac-address.txt mujina.env; do
			cfg_path="$BOOT_DIR/$cfg"
			if [ -f "$cfg_path" ] && [ ! -L "$cfg_path" ]; then
				cp "$cfg_path" "$BACKUP_DIR/$cfg"
				info "  preserved $cfg_path -> $BACKUP_DIR/$cfg"
			fi
		done
	fi

	# Write SHA256SUMS manifest inside the backup directory.
	(
		cd "$BACKUP_DIR"
		: > SHA256SUMS
		for f in *.bin *.log RESTORE-MAP.txt proc-mtd.txt mac-address.txt mujina.env; do
			[ -f "$f" ] || continue
			sha256sum "$f" >> SHA256SUMS
		done
	)
	info "backup complete; manifest written to $BACKUP_DIR/SHA256SUMS"

	if [ "$BACKUP_UNCORRECTABLE" -gt 0 ]; then
		die "the backup hit $BACKUP_UNCORRECTABLE uncorrectable ECC read(s), so parts of it are damaged. NAND has not been changed. The backup and its nanddump logs are in $BACKUP_DIR. Check the kernel NAND ECC setting first, then take the backup again (with --backup-dir on another partition if this one may be at fault). Use --skip-backup only if you already hold a full, checked NAND backup on another computer (see the guide)."
	fi
}

# Step 7: after the backup, show how to copy it off and check it, and ask
# again before the first erase. --yes skips the question, not the message;
# with --skip-backup there is nothing to copy, so this step is skipped.
confirm_erase() {
	[ "$SKIP_BACKUP" -eq 0 ] || return 0
	backup_name=$(basename "$BACKUP_DIR")
	printf '\nBackup finished: %s\n' "$BACKUP_DIR"
	printf 'ECC during backup: %s uncorrectable, %s corrected bitflip(s) (nanddump-*.log).\n' \
		"$BACKUP_UNCORRECTABLE" "$BACKUP_CORRECTED"
	printf 'Copy it to your computer and check it before NAND is erased, for example:\n'
	printf '  scp -O -r root@<miner>:%s ./%s\n' "$BACKUP_DIR" "$backup_name"
	printf '  cd %s && sha256sum -c SHA256SUMS\n' "$backup_name"
	printf 'RESTORE-MAP.txt in the backup lists which file belongs to which partition.\n\n'
	if [ "$ASSUME_YES" -eq 1 ]; then
		return 0
	fi
	printf 'Type ERASE to erase NAND and install, or anything else to stop (the backup is kept): '
	if ! IFS= read -r answer; then
		die "aborted before erasing (no answer); NAND has not been changed"
	fi
	if [ "$answer" != "ERASE" ]; then
		die "aborted by user before erasing; NAND has not been changed"
	fi
}

# Usable bytes in a partition: its eraseblocks minus the bad and BBT blocks
# the kernel reports (each counts as 0 when sysfs does not report it).
usable_bytes() {
	bad=$(read_sysfs_uint "$SYSFS_MTD_DIR/$1/bad_blocks")
	bbt=$(read_sysfs_uint "$SYSFS_MTD_DIR/$1/bbt_blocks")
	blocks=$(($2 / $3 - ${bad:-0} - ${bbt:-0}))
	[ "$blocks" -gt 0 ] || blocks=0
	printf '%s\n' $((blocks * $3))
}

# Uncorrectable ECC reads during one nanddump ($3 is its stderr log): the
# rise in the kernel's ecc_failures counter since $2, or the number of
# "uncorrectable" lines nanddump printed, whichever is larger. The counter
# is missing on some kernels; the messages are not.
count_uncorrectable() {
	after=$(read_sysfs_uint "$SYSFS_MTD_DIR/$1/ecc_failures")
	lines=$(grep -ci 'uncorrectable' "$3" || true)
	if [ -n "$2" ] && [ -n "$after" ] && [ $((after - $2)) -gt "$lines" ]; then
		lines=$((after - $2))
	fi
	printf '%s\n' "$lines"
}

# Read an integer sysfs attribute, printing empty string if unavailable.
read_sysfs_uint() {
	if [ -r "$1" ]; then
		val=$(tr -d '[:space:]' < "$1" 2>/dev/null || true)
		case "$val" in
			''|*[!0-9]*) ;;
			*) printf '%s\n' "$val" ;;
		esac
	fi
}

# Require 4-bit ECC per 512 bytes on every partition that will be written or erased.
check_ecc_partition() {
	ecc_dev=$1
	ecc_name=$2
	ecc_str=$(read_sysfs_uint "$SYSFS_MTD_DIR/$ecc_dev/ecc_strength")
	ecc_step=$(read_sysfs_uint "$SYSFS_MTD_DIR/$ecc_dev/ecc_step_size")
	if [ "$ecc_str" != "4" ] || [ "$ecc_step" != "512" ]; then
		if [ "$ALLOW_WEAK_ECC" -eq 1 ]; then
			warn "$ecc_dev ($ecc_name): NAND ECC is '${ecc_str:-unknown}'-bit / ${ecc_step:-unknown} B; continuing only because --allow-weak-ecc was given"
			ecc_unverified=1
		else
			die "kernel reports ${ecc_str:-unknown}-bit NAND ECC per ${ecc_step:-unknown} B on $ecc_dev ($ecc_name); Antminer S9 requires 4-bit on-die ECC per 512 B (enable nand-ecc-mode = \"on-die\" in DTB, or pass --allow-weak-ecc to override)"
		fi
	fi
}

check_nand_ecc() {
	ecc_unverified=0
	while IFS="$(printf '\t')" read -r mtd_dev part_name part_size erase_size fname payload_path payload_size expected_sha; do
		check_ecc_partition "$mtd_dev" "$part_name"
	done < "$TMPDIR_WORK/plan.tsv"
	while IFS="$(printf '\t')" read -r mtd_dev part_size erase_size part_name; do
		check_ecc_partition "$mtd_dev" "$part_name"
	done < "$TMPDIR_WORK/wipe.tsv"
	if [ "$ecc_unverified" -eq 0 ]; then
		info "NAND ECC verified: 4-bit / 512 B"
	fi
}

# Stop after NAND has been changed: say what was done, what was not, and
# how to recover. Nothing after this prints success.
fail_flash() {
	printf '%s: error: %s\n' "$PROG" "$*" >&2
	printf '%s: NAND IS NOT SAFE TO BOOT. Installed and verified:%s; failed on: %s; later partitions were not written.\n' \
		"$PROG" "${FLASH_DONE:- none}" "$mtd_dev ($part_name)" >&2
	printf '%s: Keep JP4 in the SD position and the microSD card in, and do not boot from NAND.\n' "$PROG" >&2
	printf '%s: Run the installer again, or restore your backup with its RESTORE-MAP.txt (see the guide).\n' "$PROG" >&2
	if [ "$SKIP_BACKUP" -eq 0 ]; then
		printf '%s: Your backup is in %s.\n' "$PROG" "$BACKUP_DIR" >&2
	fi
	printf '%s: If erase or ECC errors repeat, the NAND may be failing; keep booting from microSD.\n' "$PROG" >&2
	exit 1
}

# Step 8: Erase, flash, and optionally verify each partition.
flash_nand() {
	wipe_saved_settings
	while IFS="$(printf '\t')" read -r mtd_dev part_name part_size erase_size fname payload_path payload_size expected_sha; do
		dev_path="$DEV_DIR/$mtd_dev"
		# Always pass an explicit block count: it keeps the kernel's BBT
		# blocks at the end of the chip, and avoids flash_erase's
		# whole-chip path, which fails with I/O errors when BBT blocks exist.
		bbt_blocks=$(read_sysfs_uint "$SYSFS_MTD_DIR/$mtd_dev/bbt_blocks")
		erase_count=$((part_size / erase_size - ${bbt_blocks:-0}))
		[ "$erase_count" -gt 0 ] || fail_flash "no usable eraseblocks on $dev_path ($part_name)"
		info "erasing $dev_path ($part_name): $erase_count blocks (keeping ${bbt_blocks:-0} BBT blocks) ..."
		# flash_erase reports a failed block on stderr and carries on, still
		# exiting 0, so any "error" line counts as a failure. Skipped bad
		# blocks are not errors.
		erase_log="$TMPDIR_WORK/erase-${mtd_dev}.log"
		if ! flash_erase -q "$dev_path" 0 "$erase_count" </dev/null 2>"$erase_log" \
			|| grep -qi 'error' "$erase_log"; then
			cat "$erase_log" >&2
			fail_flash "flash_erase failed on $dev_path ($part_name)"
		fi

		info "writing $fname ($payload_size bytes) -> $dev_path ($part_name) ..."
		nandwrite -p -q "$dev_path" "$payload_path" </dev/null || fail_flash "nandwrite failed on $dev_path ($part_name)"

		if [ "$NO_VERIFY" -eq 0 ]; then
			info "verifying readback of $dev_path ($part_name) ..."
			verify_log="$TMPDIR_WORK/verify-${mtd_dev}.log"
			verify_status="$TMPDIR_WORK/verify-${mtd_dev}.status"
			ecc_fail_before=$(read_sysfs_uint "$SYSFS_MTD_DIR/$mtd_dev/ecc_failures")
			# Stream the readback straight into sha256sum: /tmp is RAM on
			# the S9, too small for a copy of a large partition. nanddump
			# reads whole pages, so exactly payload_size bytes are hashed
			# and the rest is read and dropped (head alone would close the
			# pipe early and make nanddump fail). BusyBox sh has no
			# pipefail, so nanddump's exit status is written to a file from
			# inside the pipe and checked after it (CWE-252).
			rm -f "$verify_status"
			actual_sha=$(
				{
					# An if, so set -e cannot end this part before the status is kept.
					if nanddump -l "$payload_size" "$dev_path" </dev/null 2>"$verify_log"; then
						dump_rc=0
					else
						dump_rc=$?
					fi
					echo "$dump_rc" > "$verify_status"
				} | { head -c "$payload_size"; cat > /dev/null; } \
					| sha256sum | awk '{print tolower($1)}'
			)
			dump_status=$(cat "$verify_status" 2>/dev/null || true)
			if [ "$dump_status" != "0" ]; then
				cat "$verify_log" >&2
				fail_flash "nanddump readback failed on $dev_path ($part_name) (exit status ${dump_status:-unknown})"
			fi
			bad=$(count_uncorrectable "$mtd_dev" "$ecc_fail_before" "$verify_log")
			if [ "$bad" -gt 0 ]; then
				fail_flash "POST-WRITE ECC FAILURE on $dev_path ($part_name): $bad uncorrectable ECC read(s), even if the hash would match"
			fi
			if [ "$actual_sha" != "$expected_sha" ]; then
				fail_flash "POST-WRITE VERIFICATION FAILED on $dev_path ($part_name): expected $expected_sha, got $actual_sha"
			fi
			info "  verified $dev_path ($part_name): OK"
		fi
		FLASH_DONE="$FLASH_DONE $mtd_dev"
	done < "$TMPDIR_WORK/plan.tsv"
}

write_credential_awk() {
cat > "$TMPDIR_WORK/credentials.awk" <<'AWK'
# Only accept password hash formats supported by the image's login programs.
function cryptchars(v, n, min,    i) {
	if (length(v) < min || (n > 0 && length(v) > n)) return 0
	for (i = 1; i <= length(v); i++)
		if (index("./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz", substr(v, i, 1)) == 0)
			return 0
	return 1
}
function valid_hash(h,    a, n, salt, digest, first) {
	if (substr(h, 1, 1) != "$") return cryptchars(h, 13, 13)
	# Use a literal separator for compatibility with different awk versions.
	normalized = h
	gsub(/[$]/, "#", normalized)
	n = split(normalized, a, "#")
	first = 3
	if (n < 4 || a[1] != "") return 0
	if ((a[2] == "5" || a[2] == "6") && n == 5) {
		if (a[3] !~ /^rounds=[0-9]+$/) return 0
		first = 4
	} else if (a[2] == "2a" || a[2] == "2b" || a[2] == "2x" || a[2] == "2y") {
		return n == 4 && a[3] ~ /^[0-9][0-9]$/ && cryptchars(a[4], 53, 53)
	} else if (n != 4) return 0
	salt = a[first]
	digest = a[first + 1]
	if (a[2] == "1") return cryptchars(salt, 8, 0) && cryptchars(digest, 22, 22)
	if (a[2] == "5") return cryptchars(salt, 16, 0) && cryptchars(digest, 43, 43)
	if (a[2] == "6") return cryptchars(salt, 16, 0) && cryptchars(digest, 86, 86)
	return 0
}
function locked_hash(h) {
	return h == "!" || h == "!!" || h == "*" || (substr(h, 1, 1) == "!" && valid_hash(substr(h, 2)))
}
BEGIN { FS = ":" }
$1 == "root" {
	count++
	if (NF < 2 || NF > 9) bad = 1
	h = $2
}
END {
	if (count != 1 || bad) print "corrupt"
	else if (valid_hash(h)) print "password:" h
	else if (locked_hash(h)) print "locked:" h
	else if (h == "" || h == "x") print "empty"
	else print "corrupt"
}
AWK
}

# Classify a shadow file. Output contains the hash and must only be captured.
classify_shadow() {
	if [ ! -f "$1" ] || [ ! -r "$1" ]; then
		printf 'corrupt\n'
		return 0
	fi
	original_size=$(wc -c < "$1")
	clean_size=$(tr -d '\000\001-\010\013\014\016-\037\177' < "$1" | wc -c)
	if [ "$original_size" -ne "$clean_size" ]; then
		printf 'corrupt\n'
		return 0
	fi
	awk -f "$TMPDIR_WORK/credentials.awk" "$1"
}

# Decide which credentials NAND will receive before erasing anything.
prepare_nand_credentials() {
	[ -z "$MAP_FILE" ] || return 0
	for cmd in ubiattach ubidetach mount umount awk tr cmp "$SETUP_TOOL"; do
		command -v "$cmd" >/dev/null 2>&1 || die "missing required tool for copying credentials to NAND: $cmd"
	done
	write_credential_awk
	key_src="$TMPDIR_WORK/nand-keys"
	hash_file="$TMPDIR_WORK/nand-password"
	(
		umask 077
		: > "$key_src"
		: > "$hash_file"
	)
	default_login=""
	if [ -f "$DEFAULT_HASH_FILE" ] && [ -r "$DEFAULT_HASH_FILE" ]; then
		IFS= read -r default_login < "$DEFAULT_HASH_FILE" || :
	fi
	(umask 077; printf 'root:%s:0:0:99999:7:::\n' "$default_login" > "$TMPDIR_WORK/default-shadow")
	case "$(classify_shadow "$TMPDIR_WORK/default-shadow")" in
		password:*) ;;
		*) die "the default password hash file $DEFAULT_HASH_FILE is missing or invalid; NAND has not been changed" ;;
	esac

	"$SETUP_TOOL" --merge-keys "$BOOT_DIR/authorized_keys" "$KEY_FALLBACK" > "$key_src" ||
		die "cannot read or merge the installed SSH keys; no existing keys were removed and NAND has not been changed"

	source_class=$(classify_shadow "$SHADOW_FILE")
	selected=$default_login
	case "$source_class" in
		password:*)
			selected=${source_class#password:}
			if [ "$selected" = "$default_login" ]; then
				credential_note="NAND uses the default root password"
			else
				credential_note="NAND keeps the changed root password"
			fi
			;;
		locked:*)
			if [ -s "$key_src" ]; then
				selected=${source_class#locked:}
				credential_note="NAND keeps password login locked and uses the transferred SSH keys"
			else
				credential_note="NAND uses the default root password because the current password is locked and no valid SSH key exists"
			fi
			;;
		empty)
			credential_note="NAND uses the default root password because the current password is empty" ;;
		*)
			credential_note="NAND uses the default root password because the current shadow file is missing or corrupt" ;;
	esac
	(umask 077; printf '%s\n' "$selected" > "$hash_file")
}

announce_nand_credentials() {
	if [ -n "$MAP_FILE" ]; then
		warn "custom --map writes partitions exactly as supplied; it preserves the credentials inside those payloads and does not transfer current credentials"
		return 0
	fi
	if [ "$(cat "$TMPDIR_WORK/nand-password")" = "$default_login" ]; then
		warn "$credential_note"
		printf '%s\n' 'SECURITY WARNING: By default this image accepts logins as root with the password "root" on the console and over SSH, and its web UI and API listen on your whole local network (port 80) with no login. Anyone who can reach this miner on your network can take full control of it, change its pool and payout settings, and change voltage, frequency and fan settings, which can damage the hardware. Use it only on a network you trust, never expose it to the internet, change the root password right away with `passwd`, and see [Make the web UI local-only](#make-the-web-ui-local-only) to make the web UI and API local-only. Provided under GPL-3.0-or-later with NO WARRANTY.' >&2
	else
		info "$credential_note"
	fi
}

# Write the selected credentials to every default NAND installation and verify them.
provision_nand_keys() {
	[ -z "$MAP_FILE" ] || return 0
	key_src="$TMPDIR_WORK/nand-keys"
	hash_file="$TMPDIR_WORK/nand-password"
	root_dev=$(awk -F '\t' '$4 == "rootfs" { print $1 }' "$TMPDIR_WORK/mtd.tsv")
	root_num=${root_dev#mtd}
	key_mnt="$TMPDIR_WORK/nand-root"
	mkdir -p "$key_mnt"
	if ! ubiattach -m "$root_num" -d 7 "$DEV_DIR/ubi_ctrl"; then
		die "NAND was written, but attaching it to copy credentials failed; keep booting from SD"
	fi
	key_ok=1
	if mount -t ubifs -o rw "$DEV_DIR/ubi7_0" "$key_mnt"; then
		if [ -d "$key_mnt/etc" ] && [ ! -L "$key_mnt/etc" ] &&
		   [ ! -L "$key_mnt/etc/shadow" ] &&
		   { [ ! -e "$key_mnt/etc/shadow" ] || [ -f "$key_mnt/etc/shadow" ]; } &&
		   [ ! -L "$key_mnt/etc/dropbear" ]; then
			(
				# The shell ignores set -e here because this subshell is in a conditional.
				umask 077
				target_class=$(classify_shadow "$key_mnt/etc/shadow") || exit 1
				case "$target_class" in
					password:*) ;;
					locked:*)
						case "$(cat "$hash_file")" in
							'!'*|'*') ;;
							*) warn "repairing the missing or unusable root password entry in the NAND shadow file" ;;
						esac ;;
					*) warn "repairing the missing or unusable root password entry in the NAND shadow file" ;;
				esac
				if [ -f "$key_mnt/etc/shadow" ] && [ -r "$key_mnt/etc/shadow" ]; then
					tr -d '\000\001-\010\013\014\016-\037\177' < "$key_mnt/etc/shadow" > "$TMPDIR_WORK/target-shadow" || exit 1
					echo >> "$TMPDIR_WORK/target-shadow" || exit 1
				else
					: > "$TMPDIR_WORK/target-shadow" || exit 1
				fi
				# Read hashes from files so they never appear in a command line.
				awk -F: 'NR == FNR { h = $0; next }
					$1 != "root" && NF == 9 { print }
					END { print "root:" h ":0:0:99999:7:::" }' \
					"$hash_file" "$TMPDIR_WORK/target-shadow" > "$TMPDIR_WORK/new-shadow" || exit 1
				rm -f "$key_mnt/etc/shadow.setup" || exit 1
				cp "$TMPDIR_WORK/new-shadow" "$key_mnt/etc/shadow.setup" &&
				chmod 600 "$key_mnt/etc/shadow.setup" &&
				mv -f "$key_mnt/etc/shadow.setup" "$key_mnt/etc/shadow" || exit 1

				target_keys="$key_mnt/etc/dropbear/authorized_keys"
				[ ! -L "$target_keys" ] || exit 1
				if [ -s "$key_src" ]; then
					mkdir -p "$key_mnt/etc/dropbear" &&
					chmod 700 "$key_mnt/etc/dropbear" || exit 1
					# Keep any entries already present on the target filesystem.
					: > "$TMPDIR_WORK/target-keys" || exit 1
					if [ -e "$target_keys" ]; then
						[ -f "$target_keys" ] || exit 1
						cat "$target_keys" > "$TMPDIR_WORK/target-keys" || exit 1
						if [ -s "$target_keys" ] && [ "$(tail -c 1 "$target_keys" | wc -l)" -eq 0 ]; then
							echo >> "$TMPDIR_WORK/target-keys" || exit 1
						fi
					fi
					cat "$key_src" >> "$TMPDIR_WORK/target-keys" || exit 1
					rm -f "$key_mnt/etc/dropbear/authorized_keys.setup" || exit 1
					cp "$TMPDIR_WORK/target-keys" "$key_mnt/etc/dropbear/authorized_keys.setup" &&
					chmod 600 "$key_mnt/etc/dropbear/authorized_keys.setup" &&
					mv -f "$key_mnt/etc/dropbear/authorized_keys.setup" "$target_keys" || exit 1
					cmp -s "$TMPDIR_WORK/target-keys" "$target_keys" || exit 1
				fi

				# Carry the SD card's device and miner settings into NAND /boot.
				for cfg in mac-address.txt mujina-tune.conf mujina.env; do
					cfg_src="$BOOT_DIR/$cfg"
					if [ ! -e "$cfg_src" ] && [ ! -L "$cfg_src" ]; then
						continue
					fi
					[ -d "$BOOT_DIR" ] && [ ! -L "$BOOT_DIR" ] || exit 1
					[ -f "$cfg_src" ] && [ ! -L "$cfg_src" ] && [ -r "$cfg_src" ] || {
						warn "cannot copy $cfg_src: expected a readable regular file"
						exit 1
					}
					[ ! -L "$key_mnt/boot" ] || exit 1
					[ -d "$key_mnt/boot" ] || mkdir -p "$key_mnt/boot" || exit 1
					[ -d "$key_mnt/boot" ] || exit 1
					cfg_dst="$key_mnt/boot/$cfg"
					cfg_tmp="$key_mnt/boot/.$cfg.setup"
					[ ! -L "$cfg_dst" ] || exit 1
					{ [ ! -e "$cfg_dst" ] || [ -f "$cfg_dst" ]; } || exit 1
					rm -f "$cfg_tmp" || exit 1
					case "$cfg" in
						mac-address.txt) cfg_mode=644 ;;
						*) cfg_mode=600 ;;
					esac
					cp "$cfg_src" "$cfg_tmp" &&
					chmod "$cfg_mode" "$cfg_tmp" &&
					mv -f "$cfg_tmp" "$cfg_dst" &&
					cmp -s "$cfg_src" "$cfg_dst" || exit 1
					# Log only the file name; settings may contain pool credentials.
					info "copied and verified $cfg to NAND /boot"
				done

				final_class=$(classify_shadow "$key_mnt/etc/shadow") || exit 1
				cmp -s "$TMPDIR_WORK/new-shadow" "$key_mnt/etc/shadow" || exit 1
				case "$final_class" in
					password:*) ;;
					locked:*) [ -s "$target_keys" ] || exit 1 ;;
					*) exit 1 ;;
				esac
				exit 0
			) || key_ok=0
		else
			key_ok=0
		fi
		sync
		umount "$key_mnt" || key_ok=0
	else
		key_ok=0
	fi
	ubidetach -d 7 "$DEV_DIR/ubi_ctrl" || key_ok=0
	[ "$key_ok" -eq 1 ] || die "NAND was written, but copying credentials failed; keep booting from SD"
	info "copied and verified login credentials on NAND"
}

main() {
	parse_args "$@"
	TMPDIR_WORK=$(mktemp -d)
	check_hardware_and_boot_source
	check_required_tools
	parse_proc_mtd
	build_and_verify_plan
	check_nand_ecc
	prepare_nand_credentials
	check_backup_target
	print_plan
	announce_nand_credentials

	if [ "$DRY_RUN" -eq 1 ]; then
		info "DRY RUN: no backups were written and no NAND blocks were erased or flashed."
		exit 0
	fi

	confirm_flash
	backup_nand
	confirm_erase
	flash_nand
	provision_nand_keys
	sync

	info "NAND installation complete!"
	info "Next steps:"
	info "  1. Power off the Antminer S9 cleanly (poweroff, wait for LEDs to stop, unplug PSU)."
	info "  2. Move jumper JP4 (next to the microSD slot) back to the NAND position."
	info "  3. Remove the microSD card and power the miner back on."
	if [ "$SKIP_BACKUP" -eq 0 ]; then
		info "Your pre-flash NAND backup is saved at: $BACKUP_DIR"
	fi
}

main "$@"
