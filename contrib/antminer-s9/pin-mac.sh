#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# pin-mac.sh: keep an Antminer S9 SD card's Ethernet MAC address (and so
# its DHCP lease) when the card is re-flashed with a generic Mujina image.
#
# A generic SD image ships without /boot/mac-address.txt. On first boot the
# miner creates that file with a random locally administered unicast MAC
# (02:xx:xx:xx:xx:xx) and reuses it on every later boot. This tool runs on
# the deployer's computer against a mounted BOOT partition (the FAT
# partition that holds mujina.env):
#
#   before re-flashing:  save the card's current MAC to a file
#   after re-flashing:   write the saved MAC back to the new card
#
# The file is written in the same format the miner writes on first boot.

set -u
umask 022
LC_ALL=C
export LC_ALL

PROG=pin-mac.sh
MAC_NAME=mac-address.txt

usage() {
	cat <<EOF
Usage:
  $PROG --save-mac <file> --from-boot <dir>
  $PROG --boot-dir <dir> (--mac <addr> | --preserve-mac <file> | --from-boot <dir>)
  $PROG --check <addr>

  --save-mac <file>   Save the MAC from the mounted card in --from-boot to
                      <file> (do this before re-flashing).
  --from-boot <dir>   Mounted BOOT partition of the card being replaced.
  --boot-dir <dir>    Mounted BOOT partition of the freshly flashed card.
  --mac <addr>        MAC to pin, e.g. 02:00:00:00:00:01.
  --preserve-mac <file>
  --mac-file <file>   Pin the MAC saved earlier with --save-mac (or a copy
                      of a card's mac-address.txt). Both names do the same.
  --check <addr>      Only validate <addr> and print its normalized form.

Addresses use six hex octets separated by ':' or '-'. Multicast,
all-zeros and broadcast addresses are rejected.
EOF
}

die() {
	printf '%s: error: %s\n' "$PROG" "$*" >&2
	exit 1
}

warn() {
	printf '%s: warning: %s\n' "$PROG" "$*" >&2
}

# normalize_mac <addr>: print the lowercase ':' form, or fail with a reason.
# Only letters, digits, ':' and '-' are accepted, which also rejects
# whitespace, control characters and shell metacharacters.
normalize_mac() {
	local m=$1 sep first
	case "$m" in
		"") warn "empty MAC address"; return 1 ;;
		*[!0-9A-Za-z:-]*) warn "MAC address contains characters other than hex digits, ':' or '-'"; return 1 ;;
	esac
	m=$(printf '%s' "$m" | tr 'A-F' 'a-f')
	case "$m" in
		*-*) sep=- ;;
		*) sep=: ;;
	esac
	# Mixed separators are malformed.
	case "$sep$m" in
		-*:*|*:*-*) warn "MAC address mixes ':' and '-' separators"; return 1 ;;
	esac
	m=$(printf '%s' "$m" | tr '-' ':')
	if ! printf '%s\n' "$m" | grep -qE '^[0-9a-f]{2}(:[0-9a-f]{2}){5}$'; then
		warn "malformed MAC address (expected six octets like 02:00:00:00:00:01)"
		return 1
	fi
	first=$((0x${m%%:*}))
	if [ "$m" = "00:00:00:00:00:00" ]; then
		warn "the all-zeros MAC address cannot be used"
		return 1
	fi
	if [ "$m" = "ff:ff:ff:ff:ff:ff" ]; then
		warn "the broadcast MAC address cannot be used"
		return 1
	fi
	if [ $((first & 1)) -eq 1 ]; then
		warn "multicast MAC addresses cannot be used (the first octet is odd)"
		return 1
	fi
	if [ $((first & 2)) -eq 0 ]; then
		warn "$m is globally administered; for a custom MAC prefer a locally administered one such as 02:xx:xx:xx:xx:xx (fine when preserving this miner's existing hardware MAC)"
	fi
	printf '%s\n' "$m"
}

# Refuse symlinks and non-regular files so a planted link cannot redirect
# reads or writes somewhere else.
check_regular_or_absent() {
	if [ -L "$1" ]; then
		die "$1 is a symlink; refusing to use it"
	fi
	if [ -e "$1" ] && [ ! -f "$1" ]; then
		die "$1 exists and is not a regular file"
	fi
}

check_boot_dir() {
	[ -n "$1" ] || die "empty boot directory"
	[ -d "$1" ] || die "$1 is not a directory (mount the card's BOOT partition first)"
	[ -w "$1" ] || die "$1 is not writable"
}

# read_mac_file <file>: print the single MAC stored in a mac-address.txt or
# saved-MAC file. Comment lines (starting with '#') and blank lines are
# ignored, matching how the miner reads /boot/mac-address.txt. Exactly one
# MAC line is required; it is validated and printed normalized.
read_mac_file() {
	local f=$1 line count=0 found="" size cr
	cr=$(printf '\r')
	[ -e "$f" ] || [ -L "$f" ] || die "$f does not exist"
	check_regular_or_absent "$f"
	size=$(wc -c < "$f") || die "cannot read $f"
	[ "$size" -le 4096 ] || die "$f is too large to be a MAC address file"
	while IFS= read -r line || [ -n "$line" ]; do
		line=${line%"$cr"}
		case "$line" in
			""|"#"*) continue ;;
		esac
		count=$((count + 1))
		found=$line
	done < "$f"
	[ "$count" -eq 1 ] || die "$f must contain exactly one MAC address line (found $count)"
	normalize_mac "$found" || die "invalid MAC address in $f"
}

# write_atomic <target> <source-file>: replace <target> with the contents
# of <source-file> through a temp file in the same directory and mv, so a
# reader never sees a partial file. Runs in the main shell so die stops.
write_atomic() {
	local target=$1 src=$2 dir tmp
	case "$target" in
		*/*) dir=${target%/*} ;;
		*) dir=. ;;
	esac
	[ -d "$dir" ] || die "$dir is not a directory"
	check_regular_or_absent "$target"
	tmp=$(mktemp "$dir/.mac-address.XXXXXX") || die "cannot create a temporary file in $dir"
	if ! cat "$src" > "$tmp" || ! chmod 0644 "$tmp" || ! mv -f "$tmp" "$target"; then
		rm -f "$tmp"
		die "failed to write $target"
	fi
	sync
}

# stage <dir>: make a private temp file in <dir>; its name is left in $staged
# and removed by the EXIT trap.
staged=""
cleanup() {
	[ -z "$staged" ] || rm -f "$staged"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

stage() {
	staged=$(mktemp "$1/.mac-address.XXXXXX") || die "cannot create a temporary file in $1"
}

write_boot_mac() {
	local dir=$1 mac=$2 tmp
	check_boot_dir "$dir"
	check_regular_or_absent "$dir/$MAC_NAME"
	stage "$dir"; tmp=$staged
	# Same layout the miner writes on first boot.
	{
		printf '# Ethernet MAC address of this miner (created on first boot).\n'
		printf '# Edit the line below to change it, keep the xx:xx:xx:xx:xx:xx format.\n'
		printf '%s\n' "$mac"
	} > "$tmp" || { rm -f "$tmp"; die "failed to write $tmp"; }
	write_atomic "$dir/$MAC_NAME" "$tmp"
	rm -f "$tmp"
	printf 'Pinned MAC %s in %s/%s\n' "$mac" "$dir" "$MAC_NAME"
}

save_mac= from_boot= boot_dir= mac= mac_file= check= have_mac=0
sources=0

need_arg() {
	[ "$2" -ge 2 ] || { usage >&2; die "$1 needs a value"; }
}

while [ $# -gt 0 ]; do
	case "$1" in
		--save-mac) need_arg "$1" $#; save_mac=$2; shift 2 ;;
		--from-boot) need_arg "$1" $#; from_boot=$2; shift 2 ;;
		--boot-dir) need_arg "$1" $#; boot_dir=$2; shift 2 ;;
		--mac) need_arg "$1" $#; mac=$2; have_mac=1; sources=$((sources + 1)); shift 2 ;;
		--preserve-mac|--mac-file) need_arg "$1" $#; mac_file=$2; sources=$((sources + 1)); shift 2 ;;
		--check) need_arg "$1" $#; check=$2; shift 2 ;;
		-h|--help) usage; exit 0 ;;
		*) usage >&2; die "unknown option: $1" ;;
	esac
done

if [ -n "$check" ]; then
	[ -z "$save_mac$from_boot$boot_dir$mac_file" ] && [ "$have_mac" -eq 0 ] || die "--check cannot be combined with other options"
	normalize_mac "$check" || die "invalid MAC address"
	exit 0
fi

if [ -n "$save_mac" ]; then
	[ -z "$boot_dir" ] && [ "$sources" -eq 0 ] || die "--save-mac only goes with --from-boot"
	[ -n "$from_boot" ] || die "--save-mac needs --from-boot <dir>"
	[ -d "$from_boot" ] || die "$from_boot is not a directory"
	[ "$save_mac" != "$from_boot/$MAC_NAME" ] || die "save the MAC outside the card"
	mac=$(read_mac_file "$from_boot/$MAC_NAME") || exit 1
	case "$save_mac" in
		*/*) sdir=${save_mac%/*} ;;
		*) sdir=. ;;
	esac
	[ -d "$sdir" ] || die "$sdir is not a directory"
	stage "$sdir"; tmp=$staged
	printf '%s\n' "$mac" > "$tmp" || { rm -f "$tmp"; die "failed to write $tmp"; }
	write_atomic "$save_mac" "$tmp"
	rm -f "$tmp"
	printf 'Saved MAC %s to %s\n' "$mac" "$save_mac"
	exit 0
fi

[ -n "$boot_dir" ] || { usage >&2; die "--boot-dir <dir> is required"; }
[ -z "$from_boot" ] || sources=$((sources + 1))
[ "$sources" -eq 1 ] || { usage >&2; die "give exactly one of --mac, --mac-file or --from-boot"; }

if [ "$have_mac" -eq 1 ]; then
	mac=$(normalize_mac "$mac") || die "invalid MAC address"
elif [ -n "$mac_file" ]; then
	mac=$(read_mac_file "$mac_file") || exit 1
else
	[ -d "$from_boot" ] || die "$from_boot is not a directory"
	mac=$(read_mac_file "$from_boot/$MAC_NAME") || exit 1
fi

write_boot_mac "$boot_dir" "$mac"
