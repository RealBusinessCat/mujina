#!/bin/sh
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
# Tests for pin-mac.sh. Run: sh pin-mac.test.sh [path/to/pin-mac.sh]
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
PIN=${1:-$HERE/pin-mac.sh}
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
pass=0 fail=0

ok() { pass=$((pass + 1)); }
bad() { fail=$((fail + 1)); printf 'FAIL: %s\n' "$*"; }

# expect_ok <desc> <normalized> -- args...
expect_ok() {
	desc=$1 want=$2; shift 3
	out=$(sh "$PIN" --check "$@" 2>"$T/err"); rc=$?
	if [ $rc -eq 0 ] && [ "$out" = "$want" ]; then ok; else bad "$desc (rc=$rc out='$out')"; fi
}
expect_warn() {
	desc=$1; shift 2
	out=$(sh "$PIN" --check "$@" 2>"$T/err"); rc=$?
	if [ $rc -eq 0 ] && grep -q 'globally' "$T/err"; then ok; else bad "$desc (rc=$rc)"; fi
}
expect_bad() {
	desc=$1; shift
	out=$(sh "$PIN" --check "$@" 2>"$T/err"); rc=$?
	if [ $rc -ne 0 ] && [ -z "$out" ]; then ok; else bad "$desc (rc=$rc out='$out')"; fi
}

# Valid locally administered unicast, normalization
expect_ok local 02:00:00:00:00:01 -- 02:00:00:00:00:01
expect_ok upper 02:aa:bb:cc:dd:ee -- 02:AA:BB:CC:DD:EE
expect_ok hyphen 02:aa:bb:cc:dd:ee -- 02-AA-bb-CC-dd-EE
expect_ok la-bits 06:00:00:00:00:01 -- 06:00:00:00:00:01
expect_ok la-bits2 0a:00:00:00:00:01 -- 0a:00:00:00:00:01
expect_ok la-bits3 0e:ff:ff:ff:ff:fe -- 0e:ff:ff:ff:ff:fe
# Globally administered: allowed with a warning
expect_warn global -- 00:11:22:33:44:55
expect_warn global-even -- b8:00:00:00:00:01
# Multicast (incl. IPv4/IPv6 multicast ranges)
expect_bad mcast 01:00:5e:00:00:01
expect_bad mcast2 03:00:00:00:00:01
expect_bad mcast3 33:33:00:00:00:01
expect_bad mcast4 ff:00:00:00:00:00
# Zero / broadcast
expect_bad zeros 00:00:00:00:00:00
expect_bad zeros-hyphen 00-00-00-00-00-00
expect_bad bcast ff:ff:ff:ff:ff:ff
expect_bad bcast-upper FF:FF:FF:FF:FF:FF
# Malformed
expect_bad empty ""
expect_bad short 02:00:00:00:00
expect_bad long 02:00:00:00:00:01:02
expect_bad one-digit 2:00:00:00:00:01
expect_bad nonhex 02:00:00:00:00:0g
expect_bad mixed 02:00-00:00:00:01
expect_bad nosep 020000000001
expect_bad cisco 0200.0000.0001
expect_bad trail-sep 02:00:00:00:00:01:
expect_bad lead-space " 02:00:00:00:00:01"
expect_bad trail-space "02:00:00:00:00:01 "
expect_bad inner-space "02:00:00:00:00: 01"
expect_bad tab "$(printf '02:00:00:00:00:01\t')"
expect_bad newline "$(printf '02:00:00:00:00:01\n02:00:00:00:00:02')"
expect_bad cr "$(printf '02:00:00:00:00:01\r')"
expect_bad nul-ish "$(printf '02:00:00:00:00:01\033')"
# Injection strings
expect_bad inj1 '02:00:00:00:00:01;id'
expect_bad inj2 '$(id)'
expect_bad inj3 '`id`'
expect_bad inj4 '02:00:00:00:00:01 && id'
expect_bad inj5 '../../etc/passwd'
expect_bad inj6 '|id'
expect_bad inj7 "02:00:00:00:00:01'"
expect_bad inj8 '02:00:00:00:00:0*'

# First-boot file as the miner writes it
miner_file() {
	printf '# Ethernet MAC address of this miner (created on first boot).\n'
	printf '# Edit the line below to change it, keep the xx:xx:xx:xx:xx:xx format.\n'
	printf '%s\n' "$1"
}

# Round trip: old card -> save -> new card
mkdir -p "$T/old" "$T/new"
miner_file 02:00:00:00:00:2a > "$T/old/mac-address.txt"
if sh "$PIN" --save-mac "$T/saved" --from-boot "$T/old" >/dev/null 2>&1 && [ "$(cat "$T/saved")" = "02:00:00:00:00:2a" ]; then ok; else bad "save-mac"; fi
if sh "$PIN" --boot-dir "$T/new" --mac-file "$T/saved" >/dev/null 2>&1 && { miner_file 02:00:00:00:00:2a > "$T/expected"; cmp -s "$T/new/mac-address.txt" "$T/expected"; }; then ok; else bad "apply saved"; fi
mode=$(stat -c %a "$T/new/mac-address.txt")
[ "$mode" = 644 ] && ok || bad "mode $mode"
ls -A "$T/new" | grep -q '^\.mac-address\.' && bad "temp file left" || ok

# --preserve-mac is an alias for --mac-file
mkdir -p "$T/new4"
sh "$PIN" --boot-dir "$T/new4" --preserve-mac "$T/saved" >/dev/null 2>&1
grep -qx '02:00:00:00:00:2a' "$T/new4/mac-address.txt" && ok || bad "--preserve-mac"
sh "$PIN" --boot-dir "$T/new4" --preserve-mac "$T/saved" --mac-file "$T/saved" >/dev/null 2>&1 && bad "two aliases accepted" || ok

# Direct preserve from old card to new card, CRLF input, uppercase
mkdir -p "$T/new2"
printf '# comment\r\n02:00:00:00:00:2B\r\n' > "$T/old/mac-address.txt"
if sh "$PIN" --boot-dir "$T/new2" --from-boot "$T/old" >/dev/null 2>&1 && grep -qx '02:00:00:00:00:2b' "$T/new2/mac-address.txt"; then ok; else bad "from-boot CRLF"; fi

# --mac with hyphen/uppercase gets normalized in the file
mkdir -p "$T/new3"
sh "$PIN" --boot-dir "$T/new3" --mac 02-00-00-00-00-AA >/dev/null 2>&1
grep -qx '02:00:00:00:00:aa' "$T/new3/mac-address.txt" && ok || bad "--mac normalize"

# Overwrite existing file
sh "$PIN" --boot-dir "$T/new3" --mac 02:00:00:00:00:03 >/dev/null 2>&1
grep -qx '02:00:00:00:00:03' "$T/new3/mac-address.txt" && ok || bad "overwrite"

# Rejected pin leaves existing file untouched and no temp files
cp "$T/new3/mac-address.txt" "$T/before"
sh "$PIN" --boot-dir "$T/new3" --mac 01:00:00:00:00:03 >/dev/null 2>&1 && bad "multicast pin accepted" || ok
cmp -s "$T/before" "$T/new3/mac-address.txt" && ok || bad "rejected pin changed file"
[ "$(ls -A "$T/new3" | wc -l)" -eq 1 ] && ok || bad "leftover files after failure"

# Bad saved files
printf '02:00:00:00:00:01\n02:00:00:00:00:02\n' > "$T/two"
sh "$PIN" --boot-dir "$T/new3" --mac-file "$T/two" >/dev/null 2>&1 && bad "two MACs accepted" || ok
printf '# only comments\n' > "$T/none"
sh "$PIN" --boot-dir "$T/new3" --mac-file "$T/none" >/dev/null 2>&1 && bad "no MAC accepted" || ok
printf '02:00:00:00:00:01 extra\n' > "$T/extra"
sh "$PIN" --boot-dir "$T/new3" --mac-file "$T/extra" >/dev/null 2>&1 && bad "trailing junk accepted" || ok
sh "$PIN" --boot-dir "$T/new3" --mac-file "$T/missing" >/dev/null 2>&1 && bad "missing file accepted" || ok
head -c 5000 /dev/zero | tr '\0' a > "$T/big"
sh "$PIN" --boot-dir "$T/new3" --mac-file "$T/big" >/dev/null 2>&1 && bad "huge file accepted" || ok
mkdir -p "$T/nocard"
sh "$PIN" --save-mac "$T/s2" --from-boot "$T/nocard" >/dev/null 2>&1 && bad "save from card without MAC" || ok
[ -e "$T/s2" ] && bad "failed save created file" || ok

# Symlinks are not followed
mkdir -p "$T/sym"
ln -s "$T/victim" "$T/sym/mac-address.txt"
sh "$PIN" --boot-dir "$T/sym" --mac 02:00:00:00:00:04 >/dev/null 2>&1 && bad "symlink target written" || ok
[ -e "$T/victim" ] && bad "symlink followed" || ok
ln -s "$T/saved" "$T/savedlink"
sh "$PIN" --boot-dir "$T/new3" --mac-file "$T/savedlink" >/dev/null 2>&1 && bad "symlink source read" || ok
mkdir -p "$T/symsrc"; ln -s "$T/old/mac-address.txt" "$T/symsrc/mac-address.txt"
sh "$PIN" --save-mac "$T/s3" --from-boot "$T/symsrc" >/dev/null 2>&1 && bad "symlink on card read" || ok

# Argument errors
sh "$PIN" --boot-dir "$T/new3" >/dev/null 2>&1 && bad "no source accepted" || ok
sh "$PIN" --boot-dir "$T/new3" --mac 02:00:00:00:00:01 --mac-file "$T/saved" >/dev/null 2>&1 && bad "two sources accepted" || ok
sh "$PIN" --mac 02:00:00:00:00:01 >/dev/null 2>&1 && bad "no boot dir accepted" || ok
sh "$PIN" --boot-dir "$T/does-not-exist" --mac 02:00:00:00:00:01 >/dev/null 2>&1 && bad "missing boot dir accepted" || ok
sh "$PIN" --boot-dir "$T/new3" --mac >/dev/null 2>&1 && bad "missing value accepted" || ok
sh "$PIN" --frobnicate >/dev/null 2>&1 && bad "unknown option accepted" || ok
sh "$PIN" --save-mac "$T/s4" --from-boot "$T/old" --boot-dir "$T/new3" >/dev/null 2>&1 && bad "save with boot-dir accepted" || ok
sh "$PIN" --save-mac "$T/old/mac-address.txt" --from-boot "$T/old" >/dev/null 2>&1 && bad "save onto card accepted" || ok
sh "$PIN" --help >/dev/null 2>&1 && ok || bad "--help"

# Simulate how the miner reads the file at boot
boot_read() { tr -d '\r' < "$1" | grep -v '^#' | grep -oiE '([0-9a-f]{2}:){5}[0-9a-f]{2}' | head -n1; }
[ "$(boot_read "$T/new/mac-address.txt")" = "02:00:00:00:00:2a" ] && ok || bad "miner-style read"

printf '%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
