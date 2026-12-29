# SPDX-License-Identifier: GPL-3.0-or-later
#
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# Host test and ARMv7 musl static build of mujina-s9-guard.

CC ?= cc
CFLAGS ?= -std=c11 -Wall -Wextra -Werror -O2

.PHONY: all test arm clean

all: mujina-s9-guard

mujina-s9-guard: mujina-s9-guard.c
	$(CC) $(CFLAGS) -o $@ $<

test: test_guard
	./test_guard

test_guard: test_guard.c mujina-s9-guard.c
	$(CC) $(CFLAGS) -DGUARD_UNIT_TEST -Wno-unused-function -o $@ test_guard.c mujina-s9-guard.c

# Set CROSS to the OpenWrt musl compiler for cortex-a9 hard float.
arm: mujina-s9-guard.c
	$(CROSS) -std=c11 -Wall -Wextra -Werror -O2 -static -o mujina-s9-guard.arm $<

clean:
	rm -f mujina-s9-guard mujina-s9-guard.arm test_guard
