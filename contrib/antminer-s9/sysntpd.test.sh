#!/bin/sh
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
# Off-target tests for openwrt-files/etc/init.d/sysntpd.
# Checks that the ntpd ujail sandbox is only requested when the kernel
# exposes PID namespaces, using stub procd helpers and a fake root.
set -u

HERE=$(dirname "$0")
SCRIPT="$HERE/openwrt-files/etc/init.d/sysntpd"
TMP=$(mktemp -d /tmp/sysntpd-test.XXXXXX)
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

# Build a fake root and rewrite absolute paths in the script.
setup_root() {
	rm -rf "$TMP/root"
	mkdir -p "$TMP/root/sbin" "$TMP/root/etc/capabilities" "$TMP/root/proc/self/ns" \
		"$TMP/root/usr/sbin"
	: > "$TMP/root/usr/sbin/ntpd-hotplug"
	echo '{}' > "$TMP/root/etc/capabilities/ntpd.json"
	if [ "$1" = ujail ]; then
		: > "$TMP/root/sbin/ujail"
		chmod 0755 "$TMP/root/sbin/ujail"
	fi
	[ "$2" = pidns ] && : > "$TMP/root/proc/self/ns/pid"
	sed -e "s#/sbin/ujail#$TMP/root/sbin/ujail#g" \
	    -e "s#/etc/capabilities/#$TMP/root/etc/capabilities/#g" \
	    -e "s#/proc/self/ns/pid#$TMP/root/proc/self/ns/pid#g" \
	    -e "s#/usr/sbin/ntpd-hotplug#$TMP/root/usr/sbin/ntpd-hotplug#g" \
	    -e 's#^USE_PROCD=1#USE_PROCD=0#' \
	    -e 's|^\#!/bin/sh /etc/rc.common|#!/bin/sh|' \
	    "$SCRIPT" > "$TMP/sysntpd"
	: > "$TMP/jail.log"
	: > "$TMP/params.log"
}

run_start() {
	(
		procd_open_instance() { :; }
		procd_close_instance() { :; }
		procd_set_param() { echo "param $*" >> "$TMP/params.log"; }
		procd_append_param() { :; }
		procd_add_jail() { echo jail >> "$TMP/jail.log"; }
		procd_add_jail_mount() { :; }
		uci_load_validate() {
			enabled=1; use_dhcp=0; enable_server=0; dhcp_interface=""; interface=""
			server="pool.example"
			eval "$2 start_ntpd_instance ntp 0"
		}
		. "$TMP/sysntpd"
		# start_service only loads network helpers and validates the section.
		enabled=1; use_dhcp=0; enable_server=0; dhcp_interface=""; interface=""
		server="pool.example"
		start_ntpd_instance ntp 0
	) >/dev/null 2>&1
	wc -l < "$TMP/jail.log" | tr -d ' '
}

setup_root ujail pidns
check "ujail present, PID namespaces present: jailed" "$(run_start)" "1"

setup_root ujail nopidns
check "ujail present, no PID namespaces: not jailed" "$(run_start)" "0"

setup_root noujail pidns
check "no ujail: not jailed" "$(run_start)" "0"

# ntpd must drop to the ntp user with no_new_privs on every path,
# including kernels without PID namespaces where ujail is skipped.
check_privs() {
	for want in "param user ntp" "param group ntp" "param no_new_privs 1"; do
		if grep -qxF "$want" "$TMP/params.log"; then
			pass=$((pass + 1))
		else
			fail=$((fail + 1))
			echo "FAIL: $1: missing '$want'"
		fi
	done
}

setup_root ujail pidns
run_start > /dev/null
check_privs "ujail present, PID namespaces present"

setup_root ujail nopidns
run_start > /dev/null
check_privs "ujail present, no PID namespaces"

setup_root noujail pidns
run_start > /dev/null
check_privs "no ujail"

echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
