#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
# Tests for install-nand.sh. Run: sh install-nand.test.sh [path/to/install-nand.sh]
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
INST=${1:-$HERE/install-nand.sh}
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT

pass=0
fail=0

ok() { pass=$((pass + 1)); }
bad() { fail=$((fail + 1)); printf 'FAIL: %s\n' "$*"; }

# Create mock mtd-utils in $T/bin that operate on regular files under $T/dev.
mkdir -p "$T/bin"

cat > "$T/bin/flash_erase" <<'EOF'
#!/bin/sh
set -eu
log="${MOCK_LOG:?}"
printf 'flash_erase %s\n' "$*" >> "$log"
# Expect: flash_erase [-q] <dev> 0 <count>
if [ "$1" = "-q" ]; then shift; fi
dev=$1
# Like the real tool: report a failed block on stderr, carry on, exit 0.
if [ -n "${MOCK_ERASE_ERROR:-}" ]; then
	printf 'libmtd: error!: MEMERASE64 ioctl failed for eraseblock 0 (mtd5)\n        error 5 (I/O error)\n' >&2
fi
# Settings partitions are only erased; erased NAND reads as 0xff.
case "$(basename "$dev")" in
	mtd2|mtd6|mtd7)
		if [ -n "${MOCK_WIPE_REMNANT:-}" ]; then printf 'OLD' > "$dev"; else printf '\377\377\377\377' > "$dev"; fi ;;
	*) : > "$dev" ;;
esac
EOF

cat > "$T/bin/nandwrite" <<'EOF'
#!/bin/sh
set -eu
log="${MOCK_LOG:?}"
printf 'nandwrite %s\n' "$*" >> "$log"
while [ $# -gt 0 ]; do
	case "$1" in
		-p|-q) shift ;;
		*) break ;;
	esac
done
dev=$1
src=$2
cp "$src" "$dev"
EOF

cat > "$T/bin/nanddump" <<'EOF'
#!/bin/sh
set -eu
log="${MOCK_LOG:?}"
printf 'nanddump %s\n' "$*" >> "$log"
length=""
out=""
while [ $# -gt 0 ]; do
	case "$1" in
		-l) length=$2; shift 2 ;;
		-f) out=$2; shift 2 ;;
		-q|--omitoob) shift ;;
		*) break ;;
	esac
done
dev=$1
# Like the real tool: report uncorrectable reads on stderr and exit 0.
# MOCK_UNCORRECTABLE=backup hits full dumps, =readback hits -l reads.
case "${MOCK_UNCORRECTABLE:-}:$length" in
	backup:|readback:?*)
		printf 'ECC: 4 uncorrectable bitflip(s) at offset 0x00000000\n' >&2 ;;
esac
# Like the real tool: without -f the dump goes to stdout.
[ -n "$out" ] || out=/dev/stdout
if [ -n "$length" ]; then
	# Readbacks show what is in the work directory while they run.
	if [ -n "${MOCK_TMP_LIST:-}" ]; then
		find "${TMPDIR:-/tmp}" -type f >> "$MOCK_TMP_LIST"
	fi
	if [ -n "${MOCK_CORRUPT_READBACK:-}" ]; then
		printf 'CORRUPTED_DATA' > "$out"
		exit 0
	fi
	if [ "${MOCK_DUMP_FAIL:-}" = readback ]; then
		# Part of the data, then an error exit, as on a failed read.
		head -c $((length / 2)) "$dev" > "$out"
		printf 'nanddump: read error\n' >&2
		exit 1
	fi
	# Whole 2 KiB pages, like the real tool: the payload, then erased bytes.
	pages=$(( (length + 2047) / 2048 ))
	{
		head -c "$length" "$dev"
		head -c $((pages * 2048 - length)) /dev/zero | tr '\000' '\377'
	} > "$out"
else
	cat "$dev" > "$out"
fi
EOF

chmod +x "$T/bin/flash_erase" "$T/bin/nandwrite" "$T/bin/nanddump"

# Build host versions of the key importer to test credential transfers.
CC_TEST=${CC:-cc}
"$CC_TEST" -std=c11 -Wall -Wextra -Werror -O2 -o "$T/setup" "$HERE"/ssh-keys/*.c -lcrypt || exit 1
"$CC_TEST" -std=c11 -Wall -Wextra -Werror -O2 -DKEYS_TEST -o "$T/setup-test" "$HERE"/ssh-keys/*.c -lcrypt || exit 1
DEFAULT_FILE="$HERE/image/rootfs/etc/mujina-default-root-hash"
DEFAULT_HASH=$(cat "$DEFAULT_FILE")
# Direct test invocations must not inspect the build computer's credentials.
export MUJINA_NAND_DEFAULT_HASH="$DEFAULT_FILE"
export MUJINA_NAND_SHADOW="$T/no-shadow"
export MUJINA_NAND_KEYS_TOOL="$T/setup"
# Two structurally valid Ed25519 public keys, used only as test data.
K1='ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g'
K2='ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4/'

# Every installation checks ECC and mounts NAND to verify login credentials.
for m in 0 1 2 3 4 5 6 7 8 9; do
 mkdir -p "$T/sys/mtd$m"
 printf '4\n' > "$T/sys/mtd$m/ecc_strength"
 printf '512\n' > "$T/sys/mtd$m/ecc_step_size"
done
export MUJINA_NAND_SYSFS_MTD="$T/sys"

cat > "$T/bin/ubiattach" <<'MOCK'
#!/bin/sh
[ "$#" -eq 5 ] || exit 1
case "$5" in */ubi_ctrl) ;; *) exit 1 ;; esac
printf 'ubiattach %s\n' "$*" >> "${MOCK_LOG%/*}/ubi.log"
MOCK
cat > "$T/bin/ubidetach" <<'MOCK'
#!/bin/sh
[ "$#" -eq 3 ] || exit 1
case "$3" in */ubi_ctrl) ;; *) exit 1 ;; esac
printf 'ubidetach %s\n' "$*" >> "${MOCK_LOG%/*}/ubi.log"
MOCK
cat > "$T/bin/mount" <<'MOCK'
#!/bin/sh
# Represent the mounted NAND filesystem with a symlink for this test.
for last do :; done
[ -z "${MOCK_MOUNT_FAIL:-}" ] || exit 1
env=$(dirname "$MOCK_LOG")
target=${MOCK_NAND_ROOT:-$env/nand-root}
if [ ! -d "$target" ]; then
 mkdir -p "$target/boot" "$target/etc"
 printf 'root:%s:0:0:99999:7:::\n' "$(cat "$MUJINA_NAND_DEFAULT_HASH")" > "$target/etc/shadow"
fi
rmdir "$last"
ln -s "$target" "$last"
MOCK
cat > "$T/bin/umount" <<'MOCK'
#!/bin/sh
rm "$1"
MOCK
chmod +x "$T/bin/ubiattach" "$T/bin/ubidetach" "$T/bin/mount" "$T/bin/umount"

# Helper to build a fresh mock S9 SD-booted environment in $T/env_<name>.
setup_env() {
	envdir="$T/env_$1"
	rm -rf "$envdir"
	mkdir -p "$envdir/proc" "$envdir/dev" "$envdir/boot/nand" "$envdir/orig" "$envdir/etc" "$envdir/tmp"
	printf 'root:%s:19000:0:99999:7:::\n' "$DEFAULT_HASH" > "$envdir/etc/shadow"

	# Zynq-7010 / Antminer S9 compatible string with NUL separators.
	printf 'bitmain,antminer-s9\0xlnx,zynq-7000\0' > "$envdir/proc/compatible"
	printf 'console=ttyPS0,115200n8 root=/dev/mmcblk0p2 rootwait mem=512M mujina.fpga=ok\n' > "$envdir/proc/cmdline"
	cat > "$envdir/proc/mounts" <<'EOF'
/dev/root / squashfs ro,relatime 0 0
/dev/mmcblk0p2 /overlay ext4 rw,noatime 0 0
/dev/mmcblk0p1 /boot vfat rw,noatime 0 0
EOF

	cat > "$envdir/proc/mtd" <<'EOF'
dev:    size   erasesize  name
mtd0: 00100000 00020000 "boot"
mtd1: 00200000 00020000 "uboot"
mtd2: 00100000 00020000 "u-boot-env"
mtd3: 00400000 00020000 "fpga"
mtd4: 01000000 00020000 "kernel"
mtd5: 01000000 00020000 "rootfs"
EOF

	# Seed original NAND contents.
	printf 'ORIG_BOOT_BIN_DATA_000' > "$envdir/dev/mtd0"
	printf 'ORIG_UBOOT_IMG_DATA_111' > "$envdir/dev/mtd1"
	printf 'ORIG_UBOOT_ENV_DATA_ENV' > "$envdir/dev/mtd2"
	printf 'ORIG_FPGA_BIT_DATA_222' > "$envdir/dev/mtd3"
	printf 'ORIG_KERNEL_FIT_DATA_333' > "$envdir/dev/mtd4"
	printf 'ORIG_ROOTFS_UBI_DATA_444' > "$envdir/dev/mtd5"
	cp "$envdir/dev"/mtd* "$envdir/orig/"

	# Seed SD /boot config files.
	printf '02:00:00:00:00:42\n' > "$envdir/boot/mac-address.txt"
	printf 'MUJINA_POOL_URL=stratum+tcp://pool.example.com:3333\n' > "$envdir/boot/mujina.env"

	# Seed new payloads & SHA256SUMS.
	printf 'NEW_BOOT_BIN_PAYLOAD_v2' > "$envdir/boot/nand/boot.bin"
	printf 'NEW_UBOOT_IMG_PAYLOAD_v2' > "$envdir/boot/nand/u-boot.img"
	printf 'NEW_FPGA_BIT_PAYLOAD_v2' > "$envdir/boot/nand/system.bit.gz"
	printf 'NEW_KERNEL_FIT_PAYLOAD_v2' > "$envdir/boot/nand/fit.itb"
	printf 'NEW_ROOTFS_UBI_PAYLOAD_v2' > "$envdir/boot/nand/rootfs.ubi"
	(
		cd "$envdir/boot/nand" || exit 1
		sha256sum boot.bin u-boot.img system.bit.gz fit.itb rootfs.ubi > SHA256SUMS
	)

	# Individual tests may override parts of this environment's ECC information.
	cp -a "$T/sys" "$envdir/sys"
	: > "$envdir/mock.log"
	printf '%s\n' "$envdir"
}

run_inst() {
	envdir=$1
	shift
	PATH="$T/bin:$PATH" \
	MOCK_LOG="$envdir/mock.log" \
	MUJINA_NAND_PROC_MTD="$envdir/proc/mtd" \
	MUJINA_NAND_PROC_CMDLINE="$envdir/proc/cmdline" \
	MUJINA_NAND_PROC_MOUNTS="$envdir/proc/mounts" \
	MUJINA_NAND_DT_COMPAT="$envdir/proc/compatible" \
	MUJINA_NAND_DEV_DIR="$envdir/dev" \
	MUJINA_NAND_SYSFS_UBI="$envdir/ubi" \
	MUJINA_NAND_KEY_FALLBACK="$envdir/etc/dropbear/authorized_keys" \
	MUJINA_NAND_KEYS_TOOL="$T/setup" \
	MUJINA_NAND_DEFAULT_HASH="$DEFAULT_FILE" \
	MUJINA_NAND_SHADOW="$envdir/etc/shadow" \
	sh "$INST" --payload-dir "$envdir/boot/nand" --boot-dir "$envdir/boot" "$@"
}

# 1. Happy path: backup + erase + write + readback verify + manifest
E=$(setup_env happy)
if run_inst "$E" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then ok; else bad "happy path failed: $(cat "$E/err")"; fi
[ -f "$E/boot/bak/SHA256SUMS" ] && ok || bad "backup SHA256SUMS missing"
(cd "$E/boot/bak" && sha256sum -c SHA256SUMS >/dev/null 2>&1) && ok || bad "backup SHA256SUMS check failed"
cmp -s "$E/boot/bak/mtd0-boot.bin" "$E/orig/mtd0" && ok || bad "backup mtd0 mismatch"
cmp -s "$E/boot/bak/mtd5-rootfs.bin" "$E/orig/mtd5" && ok || bad "backup mtd5 mismatch"
cmp -s "$E/boot/bak/mtd2-u-boot-env.bin" "$E/orig/mtd2" && ok || bad "u-boot-env (mtd2) not backed up"
grep -qx 'u-boot-env:mtd2-u-boot-env.bin' "$E/boot/bak/RESTORE-MAP.txt" && ok || bad "restore map missing u-boot-env"
[ "$(grep -c '^[a-z]' "$E/boot/bak/RESTORE-MAP.txt")" -eq 6 ] && ok || bad "restore map should list 6 partitions"
grep -q 'sha256sum -c SHA256SUMS' "$E/out" && ok || bad "copy-off and checksum commands not printed"
grep -q 'ECC during backup: 0 uncorrectable' "$E/out" && ok || bad "backup ECC summary missing"
cmp -s "$E/boot/bak/mac-address.txt" "$E/boot/mac-address.txt" && ok || bad "mac-address.txt not preserved"
cmp -s "$E/boot/bak/mujina.env" "$E/boot/mujina.env" && ok || bad "mujina.env not preserved"
cmp -s "$E/boot/bak/proc-mtd.txt" "$E/proc/mtd" && ok || bad "proc-mtd.txt not preserved"
cmp -s "$E/dev/mtd0" "$E/boot/nand/boot.bin" && ok || bad "mtd0 not flashed"
cmp -s "$E/dev/mtd1" "$E/boot/nand/u-boot.img" && ok || bad "mtd1 not flashed"
[ -s "$E/dev/mtd2" ] && [ -z "$(tr -d '\377' < "$E/dev/mtd2")" ] && ok || bad "u-boot-env (mtd2) was not erased"
cmp -s "$E/dev/mtd3" "$E/boot/nand/system.bit.gz" && ok || bad "mtd3 not flashed"
cmp -s "$E/dev/mtd4" "$E/boot/nand/fit.itb" && ok || bad "mtd4 not flashed"
cmp -s "$E/dev/mtd5" "$E/boot/nand/rootfs.ubi" && ok || bad "mtd5 not flashed"
[ "$(grep -c '^flash_erase ' "$E/mock.log")" -eq 6 ] && ok || bad "expected 6 flash_erase calls"
[ "$(grep -c '^nandwrite ' "$E/mock.log")" -eq 5 ] && ok || bad "expected 5 nandwrite calls"

# 2. Rollback from backup using --map + backup's own SHA256SUMS
if PATH="$T/bin:$PATH" \
	MOCK_LOG="$E/mock.log" \
	MUJINA_NAND_PROC_MTD="$E/proc/mtd" \
	MUJINA_NAND_PROC_CMDLINE="$E/proc/cmdline" \
	MUJINA_NAND_PROC_MOUNTS="$E/proc/mounts" \
	MUJINA_NAND_DT_COMPAT="$E/proc/compatible" \
	MUJINA_NAND_DEV_DIR="$E/dev" \
	sh "$INST" --payload-dir "$E/boot/bak" --map "$E/boot/bak/RESTORE-MAP.txt" --skip-backup --yes >"$E/rb.out" 2>"$E/rb.err"; then ok; else bad "rollback failed: $(cat "$E/rb.err")"; fi
cmp -s "$E/dev/mtd0" "$E/orig/mtd0" && cmp -s "$E/dev/mtd2" "$E/orig/mtd2" && cmp -s "$E/dev/mtd5" "$E/orig/mtd5" && ok || bad "rollback content mismatch"

# 3. --dry-run: zero destructive writes, no backup dir created
E=$(setup_env dryrun)
if run_inst "$E" --backup-dir "$E/boot/bak" --dry-run >"$E/out" 2>"$E/err"; then ok; else bad "dry-run failed: $(cat "$E/err")"; fi
[ ! -e "$E/boot/bak" ] && ok || bad "dry-run created backup dir"
[ ! -s "$E/mock.log" ] && ok || bad "dry-run invoked mtd tools: $(cat "$E/mock.log")"
cmp -s "$E/dev/mtd0" "$E/orig/mtd0" && ok || bad "dry-run modified mtd0"
# These lines are quoted in the guide and must not change.
grep -qx 'install-nand\.sh: DRY RUN: no backups were written and no NAND blocks were erased or flashed.' "$E/out" \
	&& grep -q 'All payload SHA-256 checksums verified\.$' "$E/out" && ok || bad "dry-run quoted lines changed: $(cat "$E/out")"
# The backup space is shown in a dry run too, on its own line.
grep -q "NAND backup needs 41.0 MiB; [0-9]*\.[0-9] MiB free in $E/boot\.$" "$E/out" && ok || bad "dry-run backup space line: $(cat "$E/out")"

# 4. Checksum mismatch abort (zero writes)
E=$(setup_env badsum)
printf 'TAMPERED' >> "$E/boot/nand/fit.itb"
if run_inst "$E" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then bad "bad checksum accepted"; else
	grep -q 'SHA-256 mismatch' "$E/err" && [ ! -s "$E/mock.log" ] && ok || bad "bad checksum wrong err/writes: $(cat "$E/err")"
fi

# 5. Missing checksum entry abort
E=$(setup_env missingsum)
grep -v 'rootfs.ubi' "$E/boot/nand/SHA256SUMS" > "$E/boot/nand/SHA256SUMS.new"
mv "$E/boot/nand/SHA256SUMS.new" "$E/boot/nand/SHA256SUMS"
if run_inst "$E" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then bad "missing checksum accepted"; else
	grep -q 'no SHA-256 checksum found' "$E/err" && [ ! -s "$E/mock.log" ] && ok || bad "missing checksum wrong err"
fi

# 6. Oversized payload abort
E=$(setup_env oversize)
# Shrink mtd0 in /proc/mtd to 8 bytes (0x8) so boot.bin (23 bytes) exceeds it.
sed 's/^mtd0: 00100000/mtd0: 00000008/' "$E/proc/mtd" > "$E/proc/mtd.new"
mv "$E/proc/mtd.new" "$E/proc/mtd"
if run_inst "$E" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then bad "oversized payload accepted"; else
	grep -q 'exceeds partition' "$E/err" && [ ! -s "$E/mock.log" ] && ok || bad "oversized wrong err: $(cat "$E/err")"
fi

# 7. Empty payload abort
E=$(setup_env emptyfile)
: > "$E/boot/nand/boot.bin"
(cd "$E/boot/nand" && sha256sum boot.bin u-boot.img system.bit.gz fit.itb rootfs.ubi > SHA256SUMS)
if run_inst "$E" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then bad "empty payload accepted"; else
	grep -q 'empty' "$E/err" && ok || bad "empty payload wrong err: $(cat "$E/err")"
fi

# 8. Missing mtd-utils abort
E=$(setup_env notools)
if PATH="/usr/bin:/bin" \
	MOCK_LOG="$E/mock.log" \
	MUJINA_NAND_PROC_MTD="$E/proc/mtd" \
	MUJINA_NAND_PROC_CMDLINE="$E/proc/cmdline" \
	MUJINA_NAND_PROC_MOUNTS="$E/proc/mounts" \
	MUJINA_NAND_DT_COMPAT="$E/proc/compatible" \
	MUJINA_NAND_DEV_DIR="$E/dev" \
	sh "$INST" --payload-dir "$E/boot/nand" --boot-dir "$E/boot" --dry-run >"$E/out" 2>"$E/err"; then
	# Only fail if mtd-utils aren't actually installed on the host.
	if command -v flash_erase >/dev/null 2>&1 && command -v nandwrite >/dev/null 2>&1 && command -v nanddump >/dev/null 2>&1; then
		ok
	else
		bad "missing mtd-utils should have aborted"
	fi
else
	grep -q 'missing required tool' "$E/err" && ok || bad "missing tools wrong err: $(cat "$E/err")"
fi

# 9. Empty / unexpected / duplicate / malformed /proc/mtd
E=$(setup_env emptymtd)
printf 'dev:    size   erasesize  name\n' > "$E/proc/mtd"
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "empty /proc/mtd accepted"; else
	grep -q 'no MTD partitions found' "$E/err" && ok || bad "empty mtd wrong err: $(cat "$E/err")"
fi

E=$(setup_env wrongmtd)
sed 's/"rootfs"/"minerfs"/' "$E/proc/mtd" > "$E/proc/mtd.new"
mv "$E/proc/mtd.new" "$E/proc/mtd"
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "missing partition accepted"; else
	grep -q "not found in" "$E/err" && ok || bad "missing part wrong err: $(cat "$E/err")"
fi

E=$(setup_env dupmtd)
printf 'mtd5: 00100000 00020000 "boot"\n' >> "$E/proc/mtd"
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "duplicate mtd accepted"; else
	grep -q 'duplicate MTD partition' "$E/err" && ok || bad "dup mtd wrong err: $(cat "$E/err")"
fi

E=$(setup_env badmtd)
printf 'mtd5: NOTHEX 00020000 "extra"\n' >> "$E/proc/mtd"
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "malformed mtd accepted"; else
	grep -q 'malformed line' "$E/err" && ok || bad "bad mtd wrong err: $(cat "$E/err")"
fi

# 10. Non-SD boot and unsupported hardware aborts
E=$(setup_env nandboot1)
printf 'console=ttyPS0,115200 root=ubi0:rootfs ubi.mtd=4 rootfstype=ubifs rw\n' > "$E/proc/cmdline"
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "ubi cmdline accepted"; else
	grep -q 'NAND rootfs' "$E/err" && ok || bad "ubi cmdline wrong err: $(cat "$E/err")"
fi

E=$(setup_env nandboot2)
printf 'console=ttyPS0,115200 root=/dev/mtdblock2 rw\n' > "$E/proc/cmdline"
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "mtdblock cmdline accepted"; else
	grep -q 'NAND rootfs' "$E/err" && ok || bad "mtdblock cmdline wrong err: $(cat "$E/err")"
fi

E=$(setup_env nandmount)
printf 'ubi0:rootfs / ubifs rw,relatime 0 0\n' > "$E/proc/mounts"
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "ubifs root mount accepted"; else
	grep -q 'mounted on NAND' "$E/err" && ok || bad "ubifs mount wrong err: $(cat "$E/err")"
fi

E=$(setup_env wronghw)
printf 'raspberrypi,4-model-b\0brcm,bcm2711\0' > "$E/proc/compatible"
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "wrong hardware accepted"; else
	grep -q 'unsupported hardware' "$E/err" && ok || bad "wrong hw err: $(cat "$E/err")"
fi

# 11. Interactive confirmation prompt
E=$(setup_env confirm_no)
if printf 'no\n' | run_inst "$E" --backup-dir "$E/boot/bak" >"$E/out" 2>"$E/err"; then bad "confirm 'no' accepted"; else
	grep -q 'aborted by user' "$E/err" && [ ! -s "$E/mock.log" ] && ok || bad "confirm no wrong err"
fi

E=$(setup_env confirm_yes)
if printf 'YES\nERASE\n' | run_inst "$E" --backup-dir "$E/boot/bak" >"$E/out" 2>"$E/err"; then ok; else bad "confirm 'YES' + 'ERASE' failed: $(cat "$E/err")"; fi

# 11b. Second confirmation: anything but ERASE after the backup stops
# before the first erase and keeps the backup.
E=$(setup_env confirm_erase_no)
if printf 'YES\nno\n' | run_inst "$E" --backup-dir "$E/boot/bak" >"$E/out" 2>"$E/err"; then bad "second confirm 'no' accepted"; else
	grep -q 'before erasing' "$E/err" && ! grep -q '^flash_erase ' "$E/mock.log" && [ -f "$E/boot/bak/SHA256SUMS" ] \
		&& ok || bad "second confirm no wrong result: $(cat "$E/err")"
fi

# 12. Post-write readback verification failure aborts and points to backup
E=$(setup_env badverify)
if MOCK_CORRUPT_READBACK=1 run_inst "$E" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then bad "corrupt readback accepted"; else
	grep -q 'POST-WRITE VERIFICATION FAILED' "$E/err" && ok || bad "corrupt readback wrong err: $(cat "$E/err")"
fi

# 13. --skip-backup and --no-verify flags
E=$(setup_env skipflags)
if run_inst "$E" --backup-dir "$E/boot/bak" --skip-backup --no-verify --yes >"$E/out" 2>"$E/err"; then ok; else bad "skipflags failed: $(cat "$E/err")"; fi
[ ! -e "$E/boot/bak" ] && ok || bad "--skip-backup still created backup dir"
[ "$(grep -c '^nanddump ' "$E/mock.log")" -eq 0 ] && ok || bad "--skip-backup --no-verify still called nanddump"

# 14. Security / OWASP input validation
E=$(setup_env symlink_payload)
rm "$E/boot/nand/boot.bin"
ln -s "$E/orig/mtd0" "$E/boot/nand/boot.bin"
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "symlink payload accepted"; else
	grep -q 'symlink' "$E/err" && ok || bad "symlink payload wrong err: $(cat "$E/err")"
fi

E=$(setup_env traversal_map)
printf 'boot:../evil.bin\n' > "$E/bad.map"
if run_inst "$E" --map "$E/bad.map" --dry-run >"$E/out" 2>"$E/err"; then bad "traversal map accepted"; else
	grep -q 'malformed partition map' "$E/err" && ok || bad "traversal map wrong err: $(cat "$E/err")"
fi

E=$(setup_env dash_arg)
if run_inst "$E" --backup-dir "-rf" --dry-run >"$E/out" 2>"$E/err"; then bad "leading dash path accepted"; else
	grep -q "must not start with '-'" "$E/err" && ok || bad "dash path wrong err: $(cat "$E/err")"
fi

E=$(setup_env existing_bak)
mkdir -p "$E/boot/bak"
if run_inst "$E" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then bad "existing backup dir overwritten"; else
	grep -q 'already exists' "$E/err" && [ ! -s "$E/mock.log" ] && ok || bad "existing bak wrong err: $(cat "$E/err")"
fi

# 15. Insufficient free space for backup abort
E=$(setup_env nospace)
mkdir -p "$E/tinybin"
cat > "$E/tinybin/df" <<'EOF'
#!/bin/sh
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
printf '/dev/mmcblk0p1 65536 65535 1 100%% /boot\n'
EOF
chmod +x "$E/tinybin/df"
if PATH="$E/tinybin:$T/bin:$PATH" \
	MOCK_LOG="$E/mock.log" \
	MUJINA_NAND_PROC_MTD="$E/proc/mtd" \
	MUJINA_NAND_PROC_CMDLINE="$E/proc/cmdline" \
	MUJINA_NAND_PROC_MOUNTS="$E/proc/mounts" \
	MUJINA_NAND_DT_COMPAT="$E/proc/compatible" \
	MUJINA_NAND_DEV_DIR="$E/dev" \
	sh "$INST" --payload-dir "$E/boot/nand" --boot-dir "$E/boot" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then
	bad "insufficient free space accepted"
else
	grep -q 'not enough free space' "$E/err" && [ ! -s "$E/mock.log" ] && ok || bad "nospace wrong err: $(cat "$E/err")"
	# Both sizes in MiB, --backup-dir first, --skip-backup only with a
	# checked backup elsewhere.
	grep -q 'it needs 41.0 MiB and 0.0 MiB are free\. Pass --backup-dir on a partition with at least 41.0 MiB free\. Use --skip-backup only if you already hold a full, checked NAND backup on another computer' "$E/err" \
		&& ! grep -q 'or --skip-backup' "$E/err" && ok || bad "nospace wording: $(cat "$E/err")"
fi
# The same refusal, with both sizes, in a dry run.
if PATH="$E/tinybin:$T/bin:$PATH" \
	MOCK_LOG="$E/mock.log" \
	MUJINA_NAND_PROC_MTD="$E/proc/mtd" \
	MUJINA_NAND_PROC_CMDLINE="$E/proc/cmdline" \
	MUJINA_NAND_PROC_MOUNTS="$E/proc/mounts" \
	MUJINA_NAND_DT_COMPAT="$E/proc/compatible" \
	MUJINA_NAND_DEV_DIR="$E/dev" \
	sh "$INST" --payload-dir "$E/boot/nand" --boot-dir "$E/boot" --backup-dir "$E/boot/bak" --dry-run >"$E/out" 2>"$E/err"; then
	bad "dry run with too little space passed"
else
	grep -q 'NAND backup needs 41.0 MiB; 0.0 MiB free' "$E/out" && grep -q 'it needs 41.0 MiB and 0.0 MiB are free' "$E/err" \
		&& ok || bad "dry-run nospace: $(cat "$E/out" "$E/err")"
fi

# 16. Weak NAND ECC (<4-bit) refused unless --allow-weak-ecc is passed
E=$(setup_env weakecc)
mkdir -p "$E/sys/mtd0"
printf '1\n' > "$E/sys/mtd0/ecc_strength"
printf '512\n' > "$E/sys/mtd0/ecc_step_size"
if MUJINA_NAND_SYSFS_MTD="$E/sys" run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
	bad "1-bit ECC was accepted without --allow-weak-ecc"
else
	grep -q 'requires 4-bit on-die ECC' "$E/err" && [ ! -s "$E/mock.log" ] && ok || bad "weakecc wrong err: $(cat "$E/err")"
fi
if MUJINA_NAND_SYSFS_MTD="$E/sys" run_inst "$E" --skip-backup --allow-weak-ecc --yes >"$E/out" 2>"$E/err"; then
	ok
else
	bad "--allow-weak-ecc failed: $(cat "$E/err")"
fi

# 17. 4-bit on-die ECC passes and BBT tail blocks are preserved on rootfs (mtd4)
E=$(setup_env bbt)
for m in mtd0 mtd1 mtd2 mtd3 mtd4 mtd5; do
	mkdir -p "$E/sys/$m"
	printf '4\n' > "$E/sys/$m/ecc_strength"
	printf '512\n' > "$E/sys/$m/ecc_step_size"
	printf '0\n' > "$E/sys/$m/ecc_failures"
	printf '0\n' > "$E/sys/$m/bbt_blocks"
done
printf '4\n' > "$E/sys/mtd5/bbt_blocks"
if MUJINA_NAND_SYSFS_MTD="$E/sys" run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
	grep -q 'NAND ECC verified: 4-bit / 512 B' "$E/out" && ok || bad "missing ECC verified log"
	# mtd5 in mock proc/mtd is 0x01000000 / 0x00020000 = 128 blocks; minus 4 BBT = 124
	grep -q "flash_erase -q $E/dev/mtd5 0 124$" "$E/mock.log" && ok || bad "mtd5 BBT tail not preserved: $(cat "$E/mock.log")"
	# mtd0 is 1 MiB = 8 blocks: an explicit count, never the whole-chip "0 0".
	grep -q "flash_erase -q $E/dev/mtd0 0 8$" "$E/mock.log" && ok || bad "mtd0 should erase 0 8"
else
	bad "4-bit ECC + BBT run failed: $(cat "$E/err")"
fi

# 18. Post-write ECC failure delta aborts cleanly
E=$(setup_env eccfail)
mkdir -p "$E/sys/mtd0"
printf '4\n' > "$E/sys/mtd0/ecc_strength"
printf '512\n' > "$E/sys/mtd0/ecc_step_size"
printf '0\n' > "$E/sys/mtd0/ecc_failures"
mkdir -p "$E/eccbin"
cat > "$E/eccbin/nanddump" <<EOF
#!/bin/sh
set -eu
case " \$@" in *" $E/dev/mtd0"*) printf '1\n' > "$E/sys/mtd0/ecc_failures" ;; esac
exec "$T/bin/nanddump" "\$@"
EOF
chmod +x "$E/eccbin/nanddump"
if PATH="$E/eccbin:$T/bin:$PATH" \
	MOCK_LOG="$E/mock.log" \
	MUJINA_NAND_PROC_MTD="$E/proc/mtd" \
	MUJINA_NAND_PROC_CMDLINE="$E/proc/cmdline" \
	MUJINA_NAND_PROC_MOUNTS="$E/proc/mounts" \
	MUJINA_NAND_DT_COMPAT="$E/proc/compatible" \
	MUJINA_NAND_DEV_DIR="$E/dev" \
	MUJINA_NAND_SYSFS_MTD="$E/sys" \
	sh "$INST" --payload-dir "$E/boot/nand" --boot-dir "$E/boot" --skip-backup --yes >"$E/out" 2>"$E/err"; then
	bad "post-write ECC failure delta accepted"
else
	grep -q 'POST-WRITE ECC FAILURE' "$E/err" && ok || bad "eccfail wrong err: $(cat "$E/err")"
fi

# 19. Uncorrectable ECC while taking the backup stops before any erase
E=$(setup_env eccbackup)
if MOCK_UNCORRECTABLE=backup run_inst "$E" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then
	bad "uncorrectable ECC during backup accepted"
else
	grep -q 'uncorrectable ECC read' "$E/err" && grep -q 'NAND has not been changed' "$E/err" \
		&& ! grep -q '^flash_erase ' "$E/mock.log" && [ -s "$E/boot/bak/nanddump-mtd0.log" ] \
		&& ok || bad "eccbackup wrong result: $(cat "$E/err")"
	# Take the backup again first; --skip-backup only with a checked backup elsewhere.
	grep -q 'then take the backup again (with --backup-dir on another partition' "$E/err" \
		&& grep -q 'Use --skip-backup only if you already hold a full, checked NAND backup on another computer' "$E/err" \
		&& ! grep -q 're-run with --skip-backup' "$E/err" && ok || bad "eccbackup wording: $(cat "$E/err")"
fi

# 20. Uncorrectable ECC on readback is caught from nanddump's messages when
# the kernel has no ecc_failures counter, even though the hash matches
E=$(setup_env eccreadback)
if MOCK_UNCORRECTABLE=readback run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
	bad "uncorrectable ECC on readback accepted"
else
	grep -q 'POST-WRITE ECC FAILURE' "$E/err" && grep -q 'NAND IS NOT SAFE TO BOOT' "$E/err" \
		&& ! grep -q 'verified OK\|installation complete' "$E/out" \
		&& ok || bad "eccreadback wrong result: $(cat "$E/err")"
fi

# 21. flash_erase error lines stop the install even though it exits 0
E=$(setup_env eraseerr)
if MOCK_ERASE_ERROR=1 run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
	bad "flash_erase error accepted"
else
	grep -q 'flash_erase failed' "$E/err" && grep -q 'NAND IS NOT SAFE TO BOOT' "$E/err" \
		&& ! grep -q '^nandwrite ' "$E/mock.log" && ! grep -q 'installation complete' "$E/out" \
		&& ok || bad "eraseerr wrong result: $(cat "$E/err")"
fi

# 22. A --backup-dir whose parent is missing stops before the first prompt
E=$(setup_env noparent)
if printf '' | run_inst "$E" --backup-dir "$E/missing/bak" >"$E/out" 2>"$E/err"; then bad "missing backup parent accepted"; else
	grep -q 'backup parent directory is not a directory' "$E/err" && ! grep -q 'Type YES' "$E/out" \
		&& [ ! -s "$E/mock.log" ] && ok || bad "noparent wrong result: $(cat "$E/err")"
fi

# 23. Payload longer than U-Boot reads from fpga (2 MiB) is refused
E=$(setup_env ubootlimit)
head -c 2097153 /dev/zero > "$E/boot/nand/system.bit.gz"
(cd "$E/boot/nand" && sha256sum boot.bin u-boot.img system.bit.gz fit.itb rootfs.ubi > SHA256SUMS)
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then bad "over-long fpga payload accepted"; else
	grep -q 'U-Boot reads' "$E/err" && ok || bad "ubootlimit wrong err: $(cat "$E/err")"
fi

# 24. Bad blocks reduce the usable space and are checked before any erase
E=$(setup_env badblocks)
mkdir -p "$E/sys/mtd0"
printf '8\n' > "$E/sys/mtd0/bad_blocks"
if MUJINA_NAND_SYSFS_MTD="$E/sys" run_inst "$E" --skip-backup --allow-weak-ecc --yes >"$E/out" 2>"$E/err"; then
	bad "payload larger than usable space accepted"
else
	grep -q 'usable space' "$E/err" && [ ! -s "$E/mock.log" ] && ok || bad "badblocks wrong err: $(cat "$E/err")"
fi

# 25. A nanddump readback that fails partway stops the install, although
# the pipe into sha256sum itself succeeds
E=$(setup_env dumpfail)
if MOCK_DUMP_FAIL=readback run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
	bad "failed readback accepted"
else
	grep -q 'nanddump readback failed on .*mtd0 (boot) (exit status 1)' "$E/err" && grep -q 'NAND IS NOT SAFE TO BOOT' "$E/err" \
		&& [ "$(grep -c '^nandwrite ' "$E/mock.log")" -eq 1 ] && ! grep -q 'installation complete' "$E/out" \
		&& ok || bad "dumpfail wrong result: $(cat "$E/err")"
fi

# 26. A payload that is not page-aligned and larger than a pipe buffer is
# hashed on exactly its own bytes, and the rest of the last page is read
# to the end (the mock fails if its output pipe closes early)
E=$(setup_env unaligned)
head -c 70001 /dev/urandom > "$E/boot/nand/system.bit.gz"
(cd "$E/boot/nand" && sha256sum boot.bin u-boot.img system.bit.gz fit.itb rootfs.ubi > SHA256SUMS)
if run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
	grep -q "verified $E/dev/mtd3 (fpga): OK" "$E/out" && grep -q 'installation complete' "$E/out" \
		&& ok || bad "unaligned output: $(cat "$E/out")"
else
	bad "unaligned payload failed: $(cat "$E/err")"
fi

# 27. Nothing is written to /tmp for the readback, and nothing is left there
E=$(setup_env notmp)
mkdir -p "$E/tmp"
if TMPDIR="$E/tmp" MOCK_TMP_LIST="$E/tmplist" run_inst "$E" --backup-dir "$E/boot/bak" --yes >"$E/out" 2>"$E/err"; then
	[ -s "$E/tmplist" ] && ! grep -q 'verify-.*\.bin' "$E/tmplist" \
		&& [ -z "$(find "$E/tmp" -mindepth 1)" ] && ok || bad "readback left files in /tmp: $(cat "$E/tmplist")"
else
	bad "notmp run failed: $(cat "$E/err")"
fi


# Fresh install also erases separate overlay and configuration partitions.
E=$(setup_env extrasettings)
printf 'mtd6: 00100000 00020000 "rootfs_data"\n' >> "$E/proc/mtd"
printf 'mtd7: 00100000 00020000 "config"\n' >> "$E/proc/mtd"
printf 'OLD_OVERLAY' > "$E/dev/mtd6"
printf 'OLD_CONFIG' > "$E/dev/mtd7"
if run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then ok; else bad "extra settings wipe failed: $(cat "$E/err")"; fi
for n in 2 6 7; do
	[ -z "$(tr -d '\377' < "$E/dev/mtd$n")" ] && ok || bad "saved settings remain on mtd$n"
done

# If erased settings can still be read, stop before writing the new system.
E=$(setup_env wipefail)
if MOCK_WIPE_REMNANT=1 run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
	bad "failed settings wipe was reported as success"
else
	grep -q 'erase verification failed' "$E/err" && ! grep -q '^nandwrite ' "$E/mock.log" &&
		ok || bad "failed settings wipe did not stop the install: $(cat "$E/err")"
fi

# An attached UBI device must stop the install before any erase.
E=$(setup_env attached)
mkdir -p "$E/ubi/ubi0"
if run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then bad "attached UBI accepted"; else
	[ ! -s "$E/mock.log" ] && ok || bad "attached UBI test changed NAND"
fi

# Default installs transfer current credentials to NAND.
prep_nand() {
	E=$(setup_env "$1")
	mkdir -p "$E/nand-root/boot" "$E/nand-root/etc"
	printf 'root:%s:19000:0:99999:7:::\n' "$DEFAULT_HASH" > "$E/nand-root/etc/shadow"
}

install_to_mock_nand() {
	if MOCK_NAND_ROOT="$E/nand-root" run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
		ok
	else
		bad "$1: NAND install failed: $(cat "$E/err")"
	fi
}

check_nand_keys() {
	printf '%s' "$2" > "$E/expected-keys"
	[ ! -e "$E/nand-root/boot/authorized_keys" ] &&
	cmp -s "$E/expected-keys" "$E/nand-root/etc/dropbear/authorized_keys" &&
		ok || bad "$1: SSH keys not transferred to NAND"
}

check_nand_password() {
	[ "$(awk -F: '$1 == "root" {print $2}' "$E/nand-root/etc/shadow")" = "$2" ] &&
		ok || bad "$1: unexpected NAND password"
}

prep_nand nandkeys
printf '%s test\r\ninvalid key\n' "$K1" > "$E/boot/authorized_keys"
MUJINA_KEYS_TEST_ROOT="$E" "$T/setup-test" --import && ok || bad "SD key import failed"
install_to_mock_nand "SD keys"
check_nand_keys "SD keys" "$K1
"
check_nand_password "SD keys" "$DEFAULT_HASH"
cmp -s "$E/boot/mujina.env" "$E/nand-root/boot/mujina.env" && ok || bad "SD pool settings were not copied to NAND"

prep_nand nandinstalled
mkdir -p "$E/etc/dropbear"
printf '%s\n' "$K2" > "$E/etc/dropbear/authorized_keys"
install_to_mock_nand "installed key"
check_nand_keys "installed key" "$K2
"
check_nand_password "installed key" "$DEFAULT_HASH"

prep_nand nandmerged
printf '%s\n' "$K1" > "$E/boot/authorized_keys"
mkdir -p "$E/etc/dropbear"
printf '%s\n' "$K2" > "$E/etc/dropbear/authorized_keys"
install_to_mock_nand "distinct keys"
check_nand_keys "distinct keys" "$K2
$K1
"

CHANGED_HASH='$6$changedsalt$uI8uM/I7b9CdkfYWcpL4S6OM42drfp9.c9r7VvZyyhteIbLDxPvSw6rcylG8LjrJeQ0Su4ILbM.1H0/qblzeR1'
SHA256_HASH='$5$changedsalt$Illb2XxRaqBAhDgTqKLbQFFnQWZGg7MKUhAAZYTRq72'
ROUNDS_HASH='$6$rounds=10000$changedsalt$IC327n0PIXjvWpBWzmRPjDSjlwDxWBwl2t6XUSXMGXudgs0eHGDLOmVEeIpNRJaVe47Q/rl6pppm2H1q4qnmD1'
MD5_HASH='$1$changeds$E0I/NeURFccNjAZwFGKcT/'
prep_nand nandpassword
printf 'root:%s:19000:0:99999:7:::\n' "$CHANGED_HASH" > "$E/etc/shadow"
install_to_mock_nand "password"
check_nand_password "changed password" "$CHANGED_HASH"
[ ! -e "$E/nand-root/boot/authorized_keys" ] && ok || bad "unexpected NAND SSH key"

prep_nand nandpasswordkeys
printf 'root:%s:19000:0:99999:7:::\n' "$CHANGED_HASH" > "$E/etc/shadow"
printf '%s\n' "$K1" > "$E/boot/authorized_keys"
install_to_mock_nand "password and key"
check_nand_password "password and key" "$CHANGED_HASH"
check_nand_keys "password and key" "$K1
"

prep_nand nandlocked
printf 'root:!:19000:0:99999:7:::\n' > "$E/etc/shadow"
install_to_mock_nand "locked password"
check_nand_password "locked password" "$DEFAULT_HASH"

for scenario in nandfresh nandinvalid nandempty; do
	prep_nand "$scenario"
	if [ "$scenario" = nandinvalid ]; then printf 'invalid key\n' > "$E/boot/authorized_keys"; fi
	if [ "$scenario" = nandempty ]; then printf 'root::19000:0:99999:7:::\n' > "$E/etc/shadow"; fi
	install_to_mock_nand "$scenario"
	[ ! -e "$E/nand-root/boot/authorized_keys" ] &&
	[ ! -e "$E/nand-root/etc/dropbear/authorized_keys" ] &&
		ok || bad "$scenario: fresh NAND unexpectedly contains SSH keys"
	check_nand_password "$scenario" "$DEFAULT_HASH"
done


# Every source-password branch, with and without SSH keys.
for scenario in default missing emptyfile corrupt truncated duplicate no_root directory locked sha256 rounds md5 literal yescrypt; do
 for withkeys in no yes; do
  prep_nand "branch-$scenario-$withkeys"
  case "$scenario" in
   missing) rm -f "$E/etc/shadow" ;;
   emptyfile) : > "$E/etc/shadow" ;;
   corrupt) printf 'garbage\000\377\n' > "$E/etc/shadow" ;;
   truncated) printf 'root:$6$salt$short:0:0:99999:7:::\n' > "$E/etc/shadow" ;;
   duplicate) printf 'root:%s:0:0:99999:7:::\nroot:%s:0:0:99999:7:::\n' "$CHANGED_HASH" "$DEFAULT_HASH" > "$E/etc/shadow" ;;
   no_root) printf 'daemon:*:0:0:99999:7:::\n' > "$E/etc/shadow" ;;
   directory) rm -f "$E/etc/shadow"; mkdir "$E/etc/shadow" ;;
   locked) printf 'root:*:0:0:99999:7:::\n' > "$E/etc/shadow" ;;
   sha256|rounds|md5)
     case "$scenario" in sha256) h=$SHA256_HASH ;; rounds) h=$ROUNDS_HASH ;; md5) h=$MD5_HASH ;; esac
     printf 'root:%s:0:0:99999:7:::\n' "$h" > "$E/etc/shadow" ;;
   literal) printf 'root:plaintextpassword:0:0:99999:7:::\n' > "$E/etc/shadow" ;;
   yescrypt) printf 'root:$y$j9T$salt$unsupported:0:0:99999:7:::\n' > "$E/etc/shadow" ;;
   default) : ;;
  esac
  if [ "$withkeys" = yes ]; then printf '%s\n' "$K1" > "$E/boot/authorized_keys"; fi
  expected=$DEFAULT_HASH
  case "$scenario" in
   sha256) expected=$SHA256_HASH ;;
   rounds) expected=$ROUNDS_HASH ;;
   md5) expected=$MD5_HASH ;;
   locked) if [ "$withkeys" = yes ]; then expected='*'; fi ;;
  esac
  install_to_mock_nand "$scenario/$withkeys"
  check_nand_password "$scenario/$withkeys" "$expected"
  if [ "$withkeys" = yes ]; then
   check_nand_keys "$scenario/$withkeys" "$K1
"
  else
   [ ! -e "$E/nand-root/etc/dropbear/authorized_keys" ] && ok || bad "$scenario: unexpected keys"
  fi
  if [ "$expected" = "$DEFAULT_HASH" ]; then
   grep -Fqx 'SECURITY WARNING: By default this image accepts logins as root with the password "root" on the console and over SSH, and its web UI and API listen on your whole local network (port 80) with no login. Anyone who can reach this miner on your network can take full control of it, change its pool and payout settings, and change voltage, frequency and fan settings, which can damage the hardware. Use it only on a network you trust, never expose it to the internet, change the root password right away with `passwd`, and see [Make the web UI local-only](#make-the-web-ui-local-only) to make the web UI and API local-only. Provided under GPL-3.0-or-later with NO WARRANTY.' "$E/err" && ok || bad "$scenario: default password warning missing"
  else
   ! grep -q 'SECURITY WARNING:' "$E/err" && ok || bad "$scenario: unexpected default password warning"
  fi
  if grep -Fq -e "$CHANGED_HASH" -e "$DEFAULT_HASH" "$E/out" "$E/err"; then
   bad "$scenario: password hash printed"
  else ok; fi
 done
done

# Repair a missing or corrupt NAND shadow, with either source password.
for scenario in missing empty corrupt duplicate locked; do
 for source in default changed; do
  prep_nand "target-$scenario-$source"
  printf 'daemon:*:0:0:99999:7:::\n' > "$E/nand-root/etc/shadow"
  case "$scenario" in
   missing) rm -f "$E/nand-root/etc/shadow" ;;
   empty) : > "$E/nand-root/etc/shadow" ;;
   corrupt) printf 'root:broken:0:0:99999:7:::\ndaemon:*:0:0:99999:7:::\n' > "$E/nand-root/etc/shadow" ;;
   duplicate) printf 'root:%s:0:0:99999:7:::\nroot:!:0:0:99999:7:::\n' "$CHANGED_HASH" >> "$E/nand-root/etc/shadow" ;;
   locked) printf 'root:!:0:0:99999:7:::\n' >> "$E/nand-root/etc/shadow" ;;
  esac
  expected=$DEFAULT_HASH
  if [ "$source" = changed ]; then
   expected=$CHANGED_HASH
   printf 'root:%s:0:0:99999:7:::\n' "$CHANGED_HASH" > "$E/etc/shadow"
  fi
  install_to_mock_nand "target $scenario/$source"
  check_nand_password "target $scenario/$source" "$expected"
  [ "$(stat -c '%a' "$E/nand-root/etc/shadow")" = 600 ] && ok || bad "target $scenario: shadow permissions"
  grep -q 'repairing' "$E/err" && ok || bad "target $scenario: repair warning missing"
  if [ "$scenario" = corrupt ]; then
   grep -q '^daemon:[*]:' "$E/nand-root/etc/shadow" && ok || bad "other shadow account lost"
  fi
 done
done

# Invalid defaults and unreadable installed keys stop before any erase.
for scenario in missing_default corrupt_default corrupt_keys; do
 prep_nand "$scenario"
 cp "$DEFAULT_FILE" "$T/default-test"
 case "$scenario" in
  missing_default) rm -f "$T/default-test" ;;
  corrupt_default) printf 'invalid\n' > "$T/default-test" ;;
  corrupt_keys) mkdir -p "$E/etc/dropbear"; printf 'bad\000data\n' > "$E/etc/dropbear/authorized_keys" ;;
 esac
 saved_default=$DEFAULT_FILE
 DEFAULT_FILE=$T/default-test
 if run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
  bad "$scenario: installation accepted"
 else
  [ ! -s "$E/mock.log" ] && grep -q 'NAND has not been changed' "$E/err" && ok || bad "$scenario: did not stop before erasing: $(cat "$E/err")"
 fi
 DEFAULT_FILE=$saved_default
done

# If the target cannot be written, fail without reporting a successful install.
for scenario in mount symlink directory; do
 prep_nand "failure-$scenario"
 MOCK_MOUNT_FAIL=
 unset MOCK_MOUNT_FAIL
 case "$scenario" in
  mount) MOCK_MOUNT_FAIL=1; export MOCK_MOUNT_FAIL ;;
  symlink) mv "$E/nand-root/etc/shadow" "$E/other-shadow"; ln -s "$E/other-shadow" "$E/nand-root/etc/shadow" ;;
  directory) rm "$E/nand-root/etc/shadow"; mkdir "$E/nand-root/etc/shadow" ;;
 esac
 if run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
  bad "$scenario: failed credential write reported success"
 else
  grep -q 'keep booting from SD' "$E/err" && ! grep -q 'installation complete' "$E/out" && ok || bad "$scenario: wrong failure: $(cat "$E/err")"
 fi
 unset MOCK_MOUNT_FAIL
done


# Each optional SD configuration file is carried to NAND independently.
for cfg in mac-address.txt mujina-tune.conf mujina.env; do
 prep_nand "carry-$cfg"
 N="$E/nand-root"
 rm -f "$E/boot/mac-address.txt" "$E/boot/mujina-tune.conf" "$E/boot/mujina.env"
 case "$cfg" in
  mac-address.txt)
   printf '02:00:00:00:00:77\n' > "$E/boot/$cfg"
   mode=644 ;;
  mujina-tune.conf)
   printf 'voltage=9000\nfrequency=600\n' > "$E/boot/$cfg"
   mode=600 ;;
  mujina.env)
   printf 'MUJINA_POOL_URL=stratum+tcp://pool.example.com:3333\r\nMUJINA_POOL_PASS=test-only\r\nMUJINA_API_LISTEN=127.0.0.1:80' > "$E/boot/$cfg"
   mode=600 ;;
 esac
 for other in mac-address.txt mujina-tune.conf mujina.env; do
  printf 'original NAND contents\n' > "$N/boot/$other"
 done
 install_to_mock_nand "carry $cfg"
 cmp -s "$E/boot/$cfg" "$N/boot/$cfg" && ok || bad "$cfg was not copied exactly to NAND"
 [ "$(stat -c '%a' "$N/boot/$cfg")" = "$mode" ] && ok || bad "$cfg NAND permissions"
 for other in mac-address.txt mujina-tune.conf mujina.env; do
  [ "$other" = "$cfg" ] && continue
  [ "$(cat "$N/boot/$other")" = 'original NAND contents' ] && ok || bad "missing $other changed NAND contents"
 done
 ! grep -q 'test-only' "$E/out" "$E/err" && ok || bad "configuration secret printed"
done

# Refuse unsafe sources and destinations instead of following symbolic links.
for cfg in mac-address.txt mujina-tune.conf mujina.env; do
 for scenario in source target; do
  prep_nand "carry-unsafe-$scenario-$cfg"
  N="$E/nand-root"
  printf 'test settings\n' > "$E/boot/$cfg"
  printf 'unchanged\n' > "$E/other-config"
  if [ "$scenario" = source ]; then
   rm -f "$E/boot/$cfg"
   ln -s "$E/other-config" "$E/boot/$cfg"
  else
   rm -f "$N/boot/$cfg"
   ln -s "$E/other-config" "$N/boot/$cfg"
  fi
  if run_inst "$E" --skip-backup --yes >"$E/out" 2>"$E/err"; then
   bad "$scenario symlink for $cfg was accepted"
  else
   grep -q 'keep booting from SD' "$E/err" &&
   [ "$(cat "$E/other-config")" = unchanged ] && ok || bad "$scenario symlink for $cfg: wrong failure"
  fi
 done
done

# Custom-map restores remain byte-for-byte restores and say so.
grep -q 'custom --map writes partitions exactly' "$T/env_happy/rb.err" && ok || bad "restore warning missing"

# A dry run must confirm 4-bit/512-byte ECC for every affected partition.
E=$(setup_env eccdry)
if run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then
 grep -q 'NAND ECC verified: 4-bit / 512 B' "$E/out" && [ ! -s "$E/mock.log" ] && ok || bad "dry run did not confirm ECC"
else bad "ECC dry run failed: $(cat "$E/err")"; fi
for scenario in missing later_missing weak stronger step wiped; do
 E=$(setup_env "ecc-$scenario")
 case "$scenario" in
  missing) for m in 0 1 2 3 4 5; do rm -f "$E/sys/mtd$m/ecc_strength"; done ;;
  later_missing) rm -f "$E/sys/mtd5/ecc_strength" ;;
  weak) echo 1 > "$E/sys/mtd5/ecc_strength" ;;
  stronger) echo 8 > "$E/sys/mtd5/ecc_strength" ;;
  step) echo 1024 > "$E/sys/mtd5/ecc_step_size" ;;
  wiped) echo 1 > "$E/sys/mtd2/ecc_strength" ;;
 esac
 if MUJINA_NAND_SYSFS_MTD="$E/sys" run_inst "$E" --dry-run >"$E/out" 2>"$E/err"; then
  bad "ECC $scenario accepted"
 else
  grep -q 'requires 4-bit on-die ECC' "$E/err" && [ ! -s "$E/mock.log" ] && ok || bad "ECC $scenario: wrong error: $(cat "$E/err")"
 fi
done

printf '%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
