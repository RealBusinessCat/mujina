# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
# Build the SSH key importer for host tests or for ARMv7.
CC ?= cc
CFLAGS ?= -std=c11 -Wall -Wextra -Werror -O2
SRCS = keys.c validate.c

.PHONY: all test arm clean
all: mujina-s9-keys

mujina-s9-keys: $(SRCS) keys.h
	$(CC) $(CFLAGS) -o $@ $(SRCS) -lcrypt

mujina-s9-keys.test: $(SRCS) keys.h
	$(CC) $(CFLAGS) -DKEYS_TEST -o $@ $(SRCS) -lcrypt

test: mujina-s9-keys.test
	python3 test-keys.py ./mujina-s9-keys.test

arm: $(SRCS) keys.h
	$(CROSS) $(CFLAGS) -static -o mujina-s9-keys.arm $(SRCS) -lcrypt

clean:
	rm -f mujina-s9-keys mujina-s9-keys.test mujina-s9-keys.arm
