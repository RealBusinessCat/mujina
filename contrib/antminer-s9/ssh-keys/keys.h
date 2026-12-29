/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 *
 * mujina-s9-keys: import validated SSH public keys from the boot partition.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stddef.h>

#ifndef SETUP_ROOT
#define SETUP_ROOT ""
#endif

#define KEY_FILE_MAX 16384

int validate_key(const char *line, char *out, size_t cap);
