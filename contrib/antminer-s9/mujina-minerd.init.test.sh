#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# Off-target tests for mujina-minerd.init. Runs start_service against a
# temporary env file with stub procd helpers and records the environment
# the daemon would be started with. Needs no miner and no OpenWrt.
set -u

HERE=$(dirname "$0")
SCRIPT="$HERE/mujina-minerd.init"
TMP=$(mktemp -d /tmp/mujina-init-test.XXXXXX)
trap 'rm -rf "$TMP"' EXIT
pass=0
fail=0

check() {
	if [ "$2" = "$3" ]; then
		pass=$((pass + 1))
	else
		fail=$((fail + 1))
		echo "FAIL: $1 (expected '$3', got '$2')"
	fi
}

if sh -n "$SCRIPT"; then
	pass=$((pass + 1))
else
	fail=$((fail + 1))
	echo "FAIL: sh -n $SCRIPT"
fi

# Copy the script with its paths pointed into $TMP and procd turned off.
: > "$TMP/mujina-minerd"
chmod 0755 "$TMP/mujina-minerd"
sed -e "s#^PROG=.*#PROG=$TMP/mujina-minerd#" \
    -e "s#^ENV_FILE=.*#ENV_FILE=$TMP/mujina-minerd.env#" \
    -e 's|^#!/bin/sh /etc/rc.common|#!/bin/sh|' \
    "$SCRIPT" > "$TMP/init"

# Runs start_service and prints the daemon's environment, one per line.
run_start() {
	(
		procd_open_instance() { :; }
		procd_close_instance() { :; }
		procd_set_param() {
			[ "$1" = env ] || return 0
			shift
			printf '%s\n' "$@"
		}
		logger() { :; }
		. "$TMP/init"
		start_service
	) 2>/dev/null
}

# 1. An existing env file without the line: saves go back to that file.
printf 'MUJINA_POOL_URL=stratum+tcp://pool.example.com:3333\n' > "$TMP/mujina-minerd.env"
check "default config path is the init env file" \
	"$(run_start | grep '^MUJINA_CONFIG_PATH=')" "MUJINA_CONFIG_PATH=$TMP/mujina-minerd.env"

# 2. No env file at all: same default.
rm -f "$TMP/mujina-minerd.env"
check "default config path without an env file" \
	"$(run_start | grep '^MUJINA_CONFIG_PATH=')" "MUJINA_CONFIG_PATH=$TMP/mujina-minerd.env"

# 3. A path the user set is kept, and passed only once.
printf 'MUJINA_CONFIG_PATH=/boot/mujina.env\n' > "$TMP/mujina-minerd.env"
check "user-set config path is kept" \
	"$(run_start | grep '^MUJINA_CONFIG_PATH=')" "MUJINA_CONFIG_PATH=/boot/mujina.env"

# 4. Pool URL schemes: only those the daemon supports are passed on.
for url in stratum+tcp://pool.example.com:3333 stratum2+tcp://pool.example.com:3336 \
	sv2://pool.example.com:3336; do
	printf 'MUJINA_POOL_URL=%s\n' "$url" > "$TMP/mujina-minerd.env"
	check "accepts $url" "$(run_start | grep -c '^MUJINA_POOL_URL=')" "1"
done
for url in stratum+ssl://pool.example.com:3333 stratum+tls://pool.example.com:3333 \
	http://pool.example.com:3333; do
	printf 'MUJINA_POOL_URL=%s\n' "$url" > "$TMP/mujina-minerd.env"
	check "rejects $url" "$(run_start | grep -c '^MUJINA_POOL_URL=')" "0"
done

# 5. The test job source switch is passed through only as 0 or 1.
printf 'MUJINA_DUMMY_SOURCE=1\n' > "$TMP/mujina-minerd.env"
check "passes MUJINA_DUMMY_SOURCE=1" "$(run_start | grep -c '^MUJINA_DUMMY_SOURCE=1$')" "1"
printf 'MUJINA_DUMMY_SOURCE=yes\n' > "$TMP/mujina-minerd.env"
check "rejects MUJINA_DUMMY_SOURCE=yes" "$(run_start | grep -c '^MUJINA_DUMMY_SOURCE=')" "0"

# 6. Hashboard switches: a list of connectors passes; anything else does not.
printf 'MUJINA_S9_CHAINS_OFF=7\n' > "$TMP/mujina-minerd.env"
check "passes MUJINA_S9_CHAINS_OFF=7" "$(run_start | grep -c '^MUJINA_S9_CHAINS_OFF=7$')" "1"
printf 'MUJINA_S9_CHAINS_OFF=6,8\n' > "$TMP/mujina-minerd.env"
check "passes MUJINA_S9_CHAINS_OFF=6,8" "$(run_start | grep -c '^MUJINA_S9_CHAINS_OFF=6,8$')" "1"
for bad in 9 '7;reboot' 'J7'; do
	printf 'MUJINA_S9_CHAINS_OFF=%s\n' "$bad" > "$TMP/mujina-minerd.env"
	check "rejects MUJINA_S9_CHAINS_OFF=$bad" "$(run_start | grep -c '^MUJINA_S9_CHAINS_OFF=')" "0"
done
printf 'MUJINA_S9_CHAINS_OFF=\n' > "$TMP/mujina-minerd.env"
check "empty MUJINA_S9_CHAINS_OFF is not passed (all boards on)" \
	"$(run_start | grep -c '^MUJINA_S9_CHAINS_OFF=')" "0"

# 7. The settings list matches the program's documented settings.
if sh "$HERE/mujina-minerd.init.settings.test.sh" "$SCRIPT" > "$TMP/settings.log"; then
	pass=$((pass + 1))
else
	fail=$((fail + 1))
	cat "$TMP/settings.log"
fi

echo "mujina-minerd.init tests: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
