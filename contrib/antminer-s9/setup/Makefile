# SPDX-License-Identifier: GPL-3.0-or-later
# Build the first-boot setup service for the host tests or for ARMv7.
CC ?= cc
CFLAGS ?= -std=c11 -Wall -Wextra -Werror -O2
SRCS = mujina-s9-setup.c storage.c validate.c

.PHONY: all test arm clean
all: mujina-s9-setup

mujina-s9-setup: $(SRCS) setup.h
	$(CC) $(CFLAGS) -o $@ $(SRCS) -lcrypt

mujina-s9-setup.test: $(SRCS) setup.h
	$(CC) $(CFLAGS) -DSETUP_TEST -o $@ $(SRCS) -lcrypt

test: mujina-s9-setup.test
	python3 test-setup.py ./mujina-s9-setup.test

arm: $(SRCS) setup.h
	$(CROSS) $(CFLAGS) -static -o mujina-s9-setup.arm $(SRCS) -lcrypt

clean:
	rm -f mujina-s9-setup mujina-s9-setup.test mujina-s9-setup.arm
