#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 RealBusinessCat and Mujina contributors
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# verify-image.sh: offline checks of an SD card image built by
# build-image.sh.
#
# Usage:
#   sh contrib/antminer-s9/image/verify-image.sh IMAGE
#   sh contrib/antminer-s9/image/verify-image.sh --with-nand IMAGE
#
# Needs mtools, squashfs-tools, device-tree-compiler, u-boot-tools and
# dosfstools. Read-only: the image is never changed.

set -eu

PATH=$PATH:/usr/local/sbin:/usr/sbin:/sbin
export PATH

WITH_NAND=0
if [ "${1:-}" = "--with-nand" ]; then WITH_NAND=1; shift; fi
[ $# -eq 1 ] || { echo "usage: sh verify-image.sh [--with-nand] IMAGE" >&2; exit 2; }
IMG=$1
HERE=$(cd "$(dirname "$0")" && pwd)

P1_OFFSET=1048576
P1_SIZE=67108864
P2_OFFSET=69206016

fails=0
ok() { echo "  ok: $*"; }
bad() { echo "  FAIL: $*"; fails=$((fails + 1)); }

for tool in mdir mcopy unsquashfs dumpimage dtc fsck.fat sha256sum python3; do
	command -v "$tool" >/dev/null 2>&1 || { echo "verify-image.sh: missing tool: $tool" >&2; exit 1; }
done
[ -f "$IMG" ] || { echo "verify-image.sh: image not found: $IMG" >&2; exit 1; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/mujina-verify.XXXXXX")
ROOT=$WORK/root
cleanup() {
	rm -rf "$WORK"
}
trap cleanup EXIT

dd if="$IMG" bs=512 skip=$((P1_OFFSET / 512)) count=$((P1_SIZE / 512)) of="$WORK/p1.fat" status=none
dd if="$IMG" bs=512 skip=$((P2_OFFSET / 512)) of="$WORK/p2.sqfs" status=none

echo "Partition table"
# MBR: partition 1 type 0x0c at LBA 2048, 131072 sectors; partition 2 type 0x83 at LBA 135168, 524288 sectors.
mbr() { dd if="$IMG" bs=1 skip="$1" count="$2" status=none | od -An -tu1 | tr -s ' ' '\n' | grep -v '^$' | tr '\n' ' '; }
le32() { set -- $1; echo $(( $1 + $2 * 256 + $3 * 65536 + $4 * 16777216 )); }
p1_type=$(mbr 450 1); p1_lba=$(le32 "$(mbr 454 4)"); p1_sectors=$(le32 "$(mbr 458 4)")
p2_type=$(mbr 466 1); p2_lba=$(le32 "$(mbr 470 4)"); p2_sectors=$(le32 "$(mbr 474 4)")
sig=$(mbr 510 2)
[ "$sig" = "85 170 " ] && ok "MBR signature" || bad "no MBR signature"
[ "$p1_type" = "12 " ] && [ "$p1_lba" = 2048 ] && [ "$p1_sectors" = 131072 ] &&
	ok "partition 1: FAT32 LBA (type 0x0c), LBA 2048, 64 MiB" ||
	bad "partition 1: type $p1_type LBA $p1_lba sectors $p1_sectors"
[ "$p2_type" = "131 " ] && [ "$p2_lba" = 135168 ] && [ "$p2_sectors" = 524288 ] &&
	ok "partition 2: Linux (type 0x83), LBA 135168, 256 MiB" ||
	bad "partition 2: type $p2_type LBA $p2_lba sectors $p2_sectors"

echo "Boot partition"
files=$(mdir -/ -b -i "$WORK/p1.fat" :: | sed 's#^::/##' | sort | tr '\n' ' ')
expected_files="README.txt boot.bin fit.itb mujina.env u-boot.img uEnv.txt "
if [ "$WITH_NAND" -eq 1 ]; then
	expected_files="README.txt boot.bin fit.itb mujina.env nand/ nand/SHA256SUMS nand/boot.bin nand/fit.itb nand/rootfs.ubi nand/system.bit.gz nand/u-boot.img system.bit.gz u-boot.img uEnv.txt "
fi
[ "$files" = "$expected_files" ] &&
	ok "boot files: $files" || bad "unexpected boot files: $files"
fsck.fat -n "$WORK/p1.fat" >/dev/null 2>&1 && ok "fsck.fat -n clean" || bad "fsck.fat -n reported problems"
for f in README.txt mujina.env uEnv.txt; do
	mcopy -n -i "$WORK/p1.fat" "::$f" "$WORK/$f"
done
cmp -s "$WORK/README.txt" "$HERE/boot/README.txt" && ok "README.txt matches the recipe" || bad "README.txt differs"
cmp -s "$WORK/mujina.env" "$HERE/boot/mujina.env" && ok "mujina.env is the generic settings file" || bad "mujina.env differs from the generic settings"
cmp -s "$WORK/uEnv.txt" "$HERE/openwrt/files-uboot/uEnv-mujina.txt" && ok "uEnv.txt matches the recipe" || bad "uEnv.txt differs"
if grep -qiE '^[[:space:]]*ethaddr=' "$WORK/uEnv.txt"; then bad "uEnv.txt sets a fixed MAC address"; else ok "uEnv.txt sets no MAC address"; fi
if [ "$WITH_NAND" -eq 1 ]; then
	mkdir "$WORK/nand"
	mcopy -o -i "$WORK/p1.fat" ::nand/* "$WORK/nand/"
	mcopy -o -i "$WORK/p1.fat" ::system.bit.gz "$WORK/system.bit.gz"
	mcopy -o -i "$WORK/p1.fat" ::fit.itb "$WORK/sd-fit.itb"
	(cd "$WORK/nand" && sha256sum -c SHA256SUMS >/dev/null 2>&1) &&
		ok "NAND payload checksums" || bad "NAND payload checksums differ"
	cmp -s "$WORK/system.bit.gz" "$WORK/nand/system.bit.gz" &&
		ok "SD and NAND use the same FPGA bitstream" || bad "SD and NAND FPGA bitstreams differ"
	cmp -s "$WORK/sd-fit.itb" "$WORK/nand/fit.itb" &&
		ok "SD and NAND use the same kernel" || bad "SD and NAND kernels differ"
	[ "$(dd if="$WORK/nand/rootfs.ubi" bs=4 count=1 2>/dev/null)" = "UBI#" ] &&
		ok "NAND root filesystem is a UBI image" || bad "NAND root filesystem is not a UBI image"
elif mdir -i "$WORK/p1.fat" ::system.bit.gz >/dev/null 2>&1; then
	bad "the image contains an FPGA bitstream"
else
	ok "no FPGA bitstream in the image (system.bit.gz is not included)"
fi
# U-Boot carries its own device tree; find it by its magic number and read
# the memory size, which must be the board's real 512 MiB.
mcopy -n -i "$WORK/p1.fat" ::u-boot.img "$WORK/u-boot.img"
dtb_at=$(LC_ALL=C grep -aboP '\xd0\x0d\xfe\xed' "$WORK/u-boot.img" | tail -n 1 | cut -d: -f1 || true)
if [ -z "$dtb_at" ]; then
	bad "U-Boot image has no device tree"
else
	tail -c "+$((dtb_at + 1))" "$WORK/u-boot.img" | dtc -I dtb -O dts -o "$WORK/u-boot.dts" - 2>/dev/null || true
	if [ ! -s "$WORK/u-boot.dts" ]; then
		bad "cannot read the U-Boot device tree"
	else
		uboot_mem=$(sed -n '/memory@0 {/,/};/s/.*reg = <\(.*\)>;.*/\1/p' "$WORK/u-boot.dts")
		[ "$uboot_mem" = "0x00 0x20000000" ] && ok "U-Boot declares 512 MiB of RAM" || bad "U-Boot memory is $uboot_mem, not 512 MiB"
	fi
fi
mcopy -n -i "$WORK/p1.fat" ::fit.itb "$WORK/fit.itb"
dumpimage -l "$WORK/fit.itb" > "$WORK/fit.txt"
grep -q "Linux-6.18.67" "$WORK/fit.txt" && ok "kernel is Linux 6.18.67" || bad "kernel version is not 6.18.67"
ksize=$(sed -n 's/.*Data Size: *\([0-9]*\) Bytes.*/\1/p' "$WORK/fit.txt" | head -n 1)
[ "$ksize" -le 8388608 ] && ok "compressed kernel is $ksize bytes (limit 8 MiB)" || bad "compressed kernel is $ksize bytes, over 8 MiB"
dumpimage -T flat_dt -p 1 -o "$WORK/board.dtb" "$WORK/fit.itb" >/dev/null 2>&1
dtc -I dtb -O dts -o "$WORK/board.dts" "$WORK/board.dtb" 2>/dev/null
grep -q 'linux,uio-name = "fan-control"' "$WORK/board.dts" && grep -q 'linux,uio-name = "chain8-work-tx"' "$WORK/board.dts" &&
	ok "device tree has the s9io UIO devices" || bad "device tree lacks the s9io UIO devices"
grep -q 'openwrt,gpio-base' "$WORK/board.dts" && ok "device tree sets the fixed GPIO bases" || bad "device tree lacks openwrt,gpio-base"
if grep -qE '(local-)?mac-address' "$WORK/board.dts"; then bad "device tree sets a MAC address"; else ok "device tree sets no MAC address"; fi
nand_status=$(awk '/nand-controller@/ {f=1} f && /status = / {print; exit}' "$WORK/board.dts")
echo "$nand_status" | grep -q okay && grep -q 'label = "u-boot-env"' "$WORK/board.dts" &&
	ok "NAND controller enabled with the S9 partition layout" || bad "NAND controller or partition layout differs: $nand_status"
grep -qE 'fclk-enable = <0x0?3>;' "$WORK/board.dts" &&
	ok "device tree keeps FCLK0 and FCLK1 enabled" || bad "device tree does not enable FCLK0 and FCLK1"

echo "Root filesystem"
unsquashfs -s "$WORK/p2.sqfs" > "$WORK/sqfs.txt" 2>&1 || bad "partition 2 is not SquashFS"
grep -q "Compression xz" "$WORK/sqfs.txt" && ok "SquashFS compression xz" || bad "SquashFS compression is not xz"
grep -q "Filters selected: arm" "$WORK/sqfs.txt" && ok "SquashFS ARM BCJ filter" || bad "SquashFS has no ARM BCJ filter"
# Extract only the paths checked below. Skipping /dev means a normal user
# can unpack the image without creating device nodes.
unsquashfs -q -d "$ROOT" "$WORK/p2.sqfs" etc usr lib >/dev/null
grep -q "r39455-b46cd5b9d4" "$ROOT/etc/openwrt_release" && ok "OpenWrt r39455-b46cd5b9d4" || bad "unexpected OpenWrt version"
for pair in \
	"rootfs/lib/functions/mujina.sh:lib/functions/mujina.sh" \
	"rootfs/usr/libexec/mujina-logtap:usr/libexec/mujina-logtap" \
	"rootfs/etc/init.d/mujina-bootlog:etc/init.d/mujina-bootlog" \
	"rootfs/etc/profile:etc/profile" \
	"rootfs/etc/mujina-default-root-hash:etc/mujina-default-root-hash" \
	"rootfs/usr/libexec/mujina-login-warning:usr/libexec/mujina-login-warning" \
	"rootfs/lib/preinit/99_00_failsafe_credentials:lib/preinit/99_00_failsafe_credentials" \
	"rootfs/etc/init.d/mujina-minerd:etc/init.d/mujina-minerd" \
	"rootfs/etc/init.d/sysntpd:etc/init.d/sysntpd" \
	"rootfs/etc/uci-defaults/99-mujina-s9:etc/uci-defaults/99-mujina-s9" \
	"rootfs/etc/init.d/dropbear:etc/init.d/dropbear" \
	"rootfs/etc/config/dropbear:etc/config/dropbear" \
"rootfs/lib/preinit/99_10_failsafe_login:lib/preinit/99_10_failsafe_login" \
		"rootfs/lib/preinit/99_10_failsafe_dropbear:lib/preinit/99_10_failsafe_dropbear" \
	"rootfs/usr/libexec/login.sh:usr/libexec/login.sh" \
	"rootfs/etc/board.d/05_fw_defaults:etc/board.d/05_fw_defaults" \
	"../pin-mac.sh:usr/sbin/pin-mac.sh"; do
	src=$HERE/${pair%%:*}
	dst=$ROOT/${pair#*:}
	if cmp -s "$src" "$dst"; then
		ok "/${pair#*:} matches the recipe"
	else
		bad "/${pair#*:} differs from the recipe"
	fi
done
[ -x "$ROOT/usr/bin/mujina-minerd" ] && ok "mujina-minerd installed" || bad "mujina-minerd missing"
file_out=$(od -An -tx1 -N4 "$ROOT/usr/bin/mujina-minerd" | tr -s ' ')
echo "$file_out" | grep -q "7f 45 4c 46" && ok "mujina-minerd is an ELF binary" || bad "mujina-minerd is not ELF"
# SSH and the console accept the root password; SSH also accepts public keys.
grep -q "PasswordAuth='on'" "$ROOT/etc/uci-defaults/99-mujina-s9" &&
grep -q "RootPasswordAuth='on'" "$ROOT/etc/uci-defaults/99-mujina-s9" &&
grep -q "option PasswordAuth 'on'" "$ROOT/etc/config/dropbear" &&
grep -q "option RootPasswordAuth 'on'" "$ROOT/etc/config/dropbear" &&
grep -Fq -- 'procd_set_param command "$PROG" -F -P "$pid_file"' "$ROOT/etc/init.d/dropbear" &&
! grep -Eq -- '-F -P "$pid_file" .*-(s|g|B)' "$ROOT/etc/init.d/dropbear" &&
grep -Fx "	procd_append_param command -j" "$ROOT/etc/init.d/dropbear" >/dev/null &&
grep -Fx "	procd_append_param command -k" "$ROOT/etc/init.d/dropbear" >/dev/null &&
grep -Fq 'dropbear -j -k ${auth_args} ${kargs}' "$ROOT/lib/preinit/99_10_failsafe_dropbear" &&
	ok "SSH accepts passwords and public keys" || bad "SSH password settings differ from the recipe"
root_hash=$(awk -F: '$1 == "root" {print $2}' "$ROOT/etc/shadow")
default_hash=$(cat "$HERE/rootfs/etc/mujina-default-root-hash")
case "$root_hash" in
	'$6'*) ok "root password is stored as a SHA-512 crypt hash" ;;
	*) bad "root password is not a SHA-512 crypt hash" ;;
esac
[ "$root_hash" = "$default_hash" ] && ok "root has the default password hash" || bad "root default password hash differs"
[ "$(stat -c '%a' "$ROOT/etc/shadow")" = 600 ] &&
[ "$(stat -c '%a' "$ROOT/etc/mujina-default-root-hash")" = 600 ] &&
	ok "password hashes are private" || bad "password hash permissions differ"
grep -q 'login -f' "$ROOT/usr/libexec/login.sh" && bad "serial console logs in automatically" || ok "serial console requires authentication"
[ -e "$ROOT/etc/dropbear/authorized_keys" ] && bad "image contains an SSH key" || ok "no SSH key baked in"
cmp -s "$HERE/../install-nand.sh" "$ROOT/usr/sbin/install-nand.sh" &&
	ok "NAND installer matches the recipe" || bad "NAND installer missing or differs"
[ -x "$ROOT/usr/bin/mujina-s9-guard" ] &&
grep -qx 'PROG=/usr/bin/mujina-s9-guard' "$ROOT/etc/init.d/mujina-minerd" &&
	ok "miner starts through mujina-s9-guard" || bad "guard missing or not used by the miner service"
for tool in flash_erase nandwrite nanddump ubiattach ubidetach; do
	[ -x "$ROOT/usr/sbin/$tool" ] || bad "$tool missing"
done
# The image includes the key importer, login warning and no setup service.
keys_bin="$ROOT/usr/bin/mujina-s9-keys"
if [ -x "$keys_bin" ] &&
   [ "$(od -An -tx1 -N4 "$keys_bin" | tr -d ' \n')" = 7f454c46 ] &&
   [ "$(od -An -tu1 -j18 -N1 "$keys_bin" | tr -d ' ')" = 40 ]; then
	ok "SSH key importer is an ARM binary"
else
	bad "SSH key importer ARM binary missing"
fi
if [ -f "$keys_bin" ] && grep -aq -E 'MUJINA_KEYS_TEST_|MUJINA_SETUP_TEST_' "$keys_bin"; then
	bad "SSH key importer contains test overrides"
else
	ok "SSH key importer has no test overrides"
fi
grep -Fq '/usr/bin/mujina-s9-keys --import' "$ROOT/etc/init.d/mujina-bootlog" &&
	ok "boot partition SSH keys are validated" || bad "boot partition SSH keys are not validated"
removed=1
for f in usr/bin/mujina-s9-setup etc/init.d/mujina-setup etc/rc.d/S13mujina-setup \
	etc/rc.d/K10mujina-setup etc/mujina-setup-done boot/setup-code.txt \
	boot/authorized_keys tmp/mujina-setup-started; do
	if [ -e "$ROOT/$f" ] || [ -L "$ROOT/$f" ]; then removed=0; fi
done
[ "$removed" -eq 1 ] && ok "no setup service or previous setup state" || bad "image contains setup service or previous setup state"
if mdir -i "$WORK/p1.fat" ::setup-code.txt >/dev/null 2>&1 ||
   mdir -i "$WORK/p1.fat" ::authorized_keys >/dev/null 2>&1; then
	bad "boot partition contains setup credentials"
else
	ok "boot partition contains no setup code or SSH key"
fi
warning=$(python3 -c 'import runpy,sys; print(runpy.run_path(sys.argv[1])["MOTD"])' "$HERE/check-security-docs.py")
mkdir -p "$WORK/login/etc"
cp "$ROOT/etc/shadow" "$WORK/login/etc/shadow"
cp "$ROOT/etc/mujina-default-root-hash" "$WORK/login/etc/mujina-default-root-hash"
if cmp -s "$ROOT/usr/libexec/mujina-login-warning" "$HERE/rootfs/usr/libexec/mujina-login-warning"; then
	# Build a native helper to exercise the warning on the verification host.
	mkdir -p "$WORK/login/usr/bin"
	${CC:-cc} -std=c11 -Wall -Wextra -Werror -DKEYS_TEST -o "$WORK/login/usr/bin/mujina-s9-keys" \
		"$HERE/../ssh-keys/keys.c" "$HERE/../ssh-keys/validate.c" -lcrypt
	MUJINA_KEYS_TEST_ROOT="$WORK/login"
	export MUJINA_KEYS_TEST_ROOT
fi
shown=$(MUJINA_LOGIN_TEST_ROOT="$WORK/login" sh "$ROOT/usr/libexec/mujina-login-warning")
awk -F: -v OFS=: '$1 == "root" { $2 = "$6$changed$hash" } {print}' "$ROOT/etc/shadow" > "$WORK/login/etc/shadow"
changed=$(MUJINA_LOGIN_TEST_ROOT="$WORK/login" sh "$ROOT/usr/libexec/mujina-login-warning")
rm -f "$WORK/login/etc/shadow"
unchecked=$(MUJINA_LOGIN_TEST_ROOT="$WORK/login" sh "$ROOT/usr/libexec/mujina-login-warning")
[ -x "$ROOT/usr/libexec/mujina-login-warning" ] &&
[ -n "$warning" ] && [ "$shown" = "$warning" ] && [ "$changed" = "$warning" ] &&
	ok "security warning appears at login before and after changing the password" ||
	bad "login security warning differs"
case "$unchecked" in
	"$warning
WARNING: could not verify default password; assume the root password is the default.")
		ok "login warning reports a failed password check" ;;
	*) bad "login warning does not report a failed password check" ;;
esac
python3 "$HERE/check-security-docs.py" --boot "$WORK/README.txt" &&
	ok "boot README and repository documentation contain the exact security warning and instructions" ||
	bad "security documentation differs"
python3 "$HERE/check-exposure.py" "$ROOT" "$WORK/p2.sqfs" "$WORK/mujina.env" &&
	ok "no port mapping, outbound tunnel or remote-access service in the image" ||
	bad "image contains a port-mapping, tunnel or remote-access component"
for name in etc/openwrt_release usr/lib/os-release etc/banner etc/banner.failsafe etc/mujina-release; do
	cmp -s "$ROOT/$name" "$HERE/rootfs/$name" && grep -q 'Release 2026-12-29' "$ROOT/$name" &&
		ok "/$name identifies Release 2026-12-29" || bad "/$name does not identify Release 2026-12-29"
done
grep -Fq '/usr/libexec/login.sh' "$ROOT/lib/preinit/99_10_failsafe_login" &&
	ok "failsafe console requires login" || bad "failsafe console does not require login"
if [ "$WITH_NAND" -eq 1 ]; then
	python3 "$HERE/check-dropbear.py" "$ROOT" "$WORK/nand/rootfs.ubi" &&
		ok "SD and NAND Dropbear disable local and remote forwarding" || bad "SD or NAND Dropbear local and remote forwarding check failed"
else
	python3 "$HERE/check-dropbear.py" "$ROOT" &&
		ok "SD Dropbear disables local and remote forwarding" || bad "SD Dropbear local and remote forwarding check failed"
fi
if [ "$WITH_NAND" -eq 1 ]; then
	python3 "$HERE/check-boot-permissions.py" "$ROOT" "$WORK/nand/rootfs.ubi" &&
		ok "SD and NAND boot permissions and log redaction" || bad "SD or NAND boot permissions or log redaction check failed"
else
	python3 "$HERE/check-boot-permissions.py" "$ROOT" &&
		ok "SD boot permissions and log redaction" || bad "SD boot permissions or log redaction check failed"
fi
python3 "$HERE/check-build-identity.py" --image "$IMG" &&
	ok "image does not contain the build machine's user or host name" ||
	bad "build identity check failed"
hostkeys=$(find "$ROOT/etc/dropbear" -name '*host_key*' 2>/dev/null || true)
[ -z "$hostkeys" ] && ok "no SSH host keys baked in" || bad "image contains SSH host keys"
if grep -qE '^MUJINA_API_LISTEN=' "$WORK/mujina.env"; then
	bad "generic settings override the web UI listen address"
else
	ok "web UI uses the init default, all network interfaces on port 80"
fi
grep -Fq 'set -- "$@" "MUJINA_API_LISTEN=0.0.0.0:80"' "$ROOT/etc/init.d/mujina-minerd" &&
cmp -s "$ROOT/etc/init.d/mujina-minerd" "$HERE/rootfs/etc/init.d/mujina-minerd" &&
grep -Fq 'api_listen=127.0.0.1:80' "$ROOT/etc/init.d/mujina-minerd" &&
	ok "init default listen address is 0.0.0.0:80" || bad "init default listen address changed"
if grep -qE '^MUJINA_POOL_URL=.+' "$WORK/mujina.env"; then bad "generic settings contain a pool URL"; else ok "no pool configured"; fi

echo
if [ "$fails" -eq 0 ]; then
	echo "verify-image.sh: all checks passed"
else
	echo "verify-image.sh: $fails check(s) failed"
	exit 1
fi
