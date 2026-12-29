# SPDX-License-Identifier: GPL-3.0-or-later
# Build the SSH key importer for host tests or for ARMv7.
CC ?= cc
CFLAGS ?= -std=c11 -Wall -Wextra -Werror -O2
SRCS = keys.c validate.c

.PHONY: all test arm clean
all: mujina-s9-keys

mujina-s9-keys: $(SRCS) keys.h
	$(CC) $(CFLAGS) -o $@ $(SRCS)

mujina-s9-keys.test: $(SRCS) keys.h
	$(CC) $(CFLAGS) -DKEYS_TEST -o $@ $(SRCS)

test: mujina-s9-keys.test
	python3 test-keys.py ./mujina-s9-keys.test

arm: $(SRCS) keys.h
	$(CROSS) $(CFLAGS) -static -o mujina-s9-keys.arm $(SRCS)

clean:
	rm -f mujina-s9-keys mujina-s9-keys.test mujina-s9-keys.arm
