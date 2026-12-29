#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# The serial console requires authentication; use SSH with a public key.

[ -t 0 ] && {
	tty_dev=$(readlink /proc/self/fd/0)
	case "$tty_dev" in
		/dev/console|/dev/tty[0-9]*)
			export TERM=${TERM:-linux}
			;;
		/dev/*)
			export TERM=vt102
			;;
	esac
}

exec /bin/login
