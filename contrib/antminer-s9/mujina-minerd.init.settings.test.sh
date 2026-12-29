#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# Keeps the init script's settings list in step with the program.
# Every setting documented in mujina-miner/src/env_help.rs must be let
# through by the init script's is_allowed_key and validate_kv with a valid
# sample value, and every key the script allows must be documented. A
# setting added to one and not the other fails this test.
#
# Usage: sh mujina-minerd.init.settings.test.sh [INIT_SCRIPT [ENV_FILE]]
# INIT_SCRIPT defaults to the repo's mujina-minerd.init. With ENV_FILE,
# every uncommented MUJINA_ line in it must get through as well (only key
# names are printed, never values).
set -u

HERE=$(dirname "$0")
SCRIPT=${1:-$HERE/mujina-minerd.init}
ENV_FILE=${2:-}
ENV_HELP=${ENV_HELP:-$HERE/../../mujina-miner/src/env_help.rs}
TMP=$(mktemp -d /tmp/mujina-init-settings.XXXXXX)
trap 'rm -rf "$TMP"' EXIT
pass=0
fail=0
ok() { pass=$((pass + 1)); }
bad() { fail=$((fail + 1)); echo "FAIL: $*"; }

# Settings the init script leaves out on purpose, with the reason.
# MUJINA_CPUMINER_*: the CPU mining backend, for development hosts; an S9
#   must not spend its CPU on it.
# MUJINA_POOL_FORCED_RATE: a test-only override of the pool share target;
#   on a real pool it submits shares below the pool difficulty.
LEFT_OUT="MUJINA_CPUMINER_THREADS MUJINA_CPUMINER_DUTY MUJINA_CPUMINER_START_NONCE MUJINA_POOL_FORCED_RATE"
# Keys only the init script reads (not settings of the program itself).
SCRIPT_ONLY="RUST_LOG MUJINA_STOP_BOSMINER"

# A valid sample value for every setting the script passes on.
sample() {
	case "$1" in
		MUJINA_LOG) echo info ;;
		MUJINA_ALLOW_UNAUTH_FALLBACK) echo 0 ;;
		MUJINA_API_LISTEN) echo 0.0.0.0:80 ;;
		MUJINA_CONFIG_PATH) echo /etc/mujina/mujina.env ;;
		MUJINA_DUMMY_SOURCE|MUJINA_USB_DISABLE|MUJINA_S9_ENABLE) echo 1 ;;
		MUJINA_S9_PROBE_ONLY|MUJINA_S9_ALLOW_PARTIAL_CHAIN|MUJINA_S9_DUMP_PIC_CAL) echo 0 ;;
		MUJINA_POOL_URL) echo stratum+tcp://pool.example.com:3333 ;;
		MUJINA_FALLBACK_POOL_URL) echo sv2://backup.example.com:3336 ;;
		MUJINA_POOL_USER|MUJINA_FALLBACK_POOL_USER) echo worker.s9 ;;
		MUJINA_POOL_PASS|MUJINA_FALLBACK_POOL_PASS) echo x ;;
		MUJINA_POOL_AUTHORITY_PUBKEY|MUJINA_FALLBACK_POOL_AUTHORITY_PUBKEY)
			echo 9auqWEzQDVyLwRDS2yCA8DnvSPeAMwbXmvTXELUmjAFzZt4fwkz ;;
		MUJINA_S9_CHAINS) echo 6,7,8 ;;
		MUJINA_S9_CHAINS_OFF) echo 7 ;;
		MUJINA_S9_VOLTAGE) echo 8.2 ;;
		MUJINA_S9_VOLTAGE_MV) echo 8200 ;;
		MUJINA_S9_FREQ_MHZ) echo 450 ;;
		MUJINA_S9_CHAIN_VOLTAGES) echo 6:8.2,7:8.1 ;;
		MUJINA_S9_CHAIN_FREQS) echo 6:450,7:375 ;;
		MUJINA_S9_CHIP_FREQS) echo 6:3=475,8:10-12=438 ;;
		MUJINA_S9_MIDSTATES) echo 4 ;;
		MUJINA_S9_CHIP_DIFFICULTY) echo 256 ;;
		MUJINA_S9_TARGET_TEMP_C) echo 75 ;;
		MUJINA_S9_FAN_SPEED) echo 100 ;;
		MUJINA_S9_MIN_FANS) echo 2 ;;
		MUJINA_S9_PROBE_HOLD_SECS) echo 30 ;;
		MUJINA_S9_ENUM_RETRIES) echo 3 ;;
		MUJINA_S9_I2C_BUS) echo /dev/i2c-0 ;;
		MUJINA_S9_AUTOTUNE) echo auto ;;
		MUJINA_S9_AUTOTUNE_MODE) echo efficiency ;;
		MUJINA_S9_TUNE_PROFILE) echo /etc/mujina/mujina-tune.conf ;;
		MUJINA_S9_TUNE_MIN_VOLTAGE) echo 8.00 ;;
		*) return 1 ;;
	esac
}

# The settings the program documents.
grep -oE 'name: "MUJINA_[A-Z0-9_]+"' "$ENV_HELP" | sed -E 's/.*"(.*)"/\1/' | sort -u > "$TMP/documented"
[ -s "$TMP/documented" ] && ok || bad "no settings found in $ENV_HELP"

# Load only is_allowed_key and validate_kv from the script under test (the
# image's script sources board helpers that do not exist here).
sed -n '/^is_allowed_key() {/,/^start_service() {/p' "$SCRIPT" | sed '$d' > "$TMP/funcs"
logger() { :; }
. "$TMP/funcs"
command -v validate_kv >/dev/null && ok || bad "validate_kv not found in $SCRIPT"

listed() { case " $2 " in *" $1 "*) return 0 ;; esac; return 1; }

# 1. Every documented setting gets through with a valid value, unless it is
#    left out on purpose (and then it must really be refused).
while read -r key; do
	if listed "$key" "$LEFT_OUT"; then
		is_allowed_key "$key" && bad "$key is left out on purpose but the script allows it" || ok
		continue
	fi
	val=$(sample "$key") || { bad "$key is in env_help.rs but has no sample value here"; continue; }
	is_allowed_key "$key" || { bad "$key is in env_help.rs but the script drops it"; continue; }
	validate_kv "$key" "$val" && ok || bad "$key: the script refuses the valid value '$val'"
done < "$TMP/documented"

# 2. Every key the script allows is documented (or script-only), so the
#    lists cannot drift the other way either.
sed -n '/^is_allowed_key() {/,/^}/p' "$SCRIPT" | grep -oE '(RUST|MUJINA)_[A-Z0-9_]+' | sort -u > "$TMP/allowed"
while read -r key; do
	listed "$key" "$SCRIPT_ONLY" && { ok; continue; }
	grep -qx "$key" "$TMP/documented" && ok || bad "$key is allowed by the script but not in env_help.rs"
done < "$TMP/allowed"
for key in $LEFT_OUT; do
	grep -qx "$key" "$TMP/documented" && ok || bad "left-out $key is no longer in env_help.rs; drop it from LEFT_OUT"
done

# 3. Values that must be refused still are (validation, not just names).
for kv in 'MUJINA_POOL_URL=http://pool.example.com' 'MUJINA_S9_CHAINS_OFF=9' \
          'MUJINA_S9_AUTOTUNE=maybe' 'MUJINA_S9_TUNE_PROFILE=/etc/../x' 'MUJINA_S9_FREQ_MHZ=450;reboot'; do
	validate_kv "${kv%%=*}" "${kv#*=}" && bad "accepted bad value ${kv%%=*}" || ok
done

# 4. Optional env file: each uncommented MUJINA_ line gets through, read
#    the way start_service reads it (CR, spaces and quotes stripped).
if [ -n "$ENV_FILE" ]; then
	tr -d '\r' < "$ENV_FILE" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//' | grep '^MUJINA_[A-Z0-9_]*=' > "$TMP/lines" || :
	[ -s "$TMP/lines" ] && ok || bad "no MUJINA_ lines in the env file"
	while IFS= read -r line; do
		key="${line%%=*}"; val="${line#*=}"
		case "$val" in \"*\") val="${val#\"}"; val="${val%\"}" ;; \'*\') val="${val#\'}"; val="${val%\'}" ;; esac
		[ -n "$val" ] || { ok; continue; }
		is_allowed_key "$key" || { bad "env file: $key is dropped"; continue; }
		validate_kv "$key" "$val" && ok || bad "env file: the value of $key is refused"
	done < "$TMP/lines"
fi

echo "mujina-minerd.init settings: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
