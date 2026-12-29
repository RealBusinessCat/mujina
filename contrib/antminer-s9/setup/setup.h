/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 *
 * mujina-s9-setup: first-boot setup over a temporary web page, or by
 * importing SSH public keys from the SD boot partition.
 * Tests compile all setup sources together and redirect paths to a test root.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stddef.h>

#ifndef SETUP_ROOT
#define SETUP_ROOT ""
#endif

#define CODE_LEN 12
#define MAX_BODY 8192
#define KEY_FILE_MAX 16384

int random_bytes(void *out, size_t len);
int constant_equal(const char *a, const char *b, size_t n);
int validate_key(const char *line, char *out, size_t cap);
int valid_password(const char *password);
int decode_form(char *body, char **fields);
void wipe(void *p, size_t n);
