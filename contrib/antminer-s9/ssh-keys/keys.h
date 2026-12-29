/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 *
 * mujina-s9-keys: import validated SSH public keys from the boot partition.
 */
/*
 * Numbers 6:24-26 (KJV)
 * The LORD bless thee, and keep thee:
 * The LORD make his face shine upon thee, and be gracious unto thee:
 * The LORD lift up his countenance upon thee, and give thee peace.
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
/* The installed file accumulates keys from several SD and SSH additions. */
#define MERGED_KEYS_MAX (128 * 1024)

int validate_key(const char *line, char *out, size_t cap);
