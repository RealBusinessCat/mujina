/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 */

/* Numbers 6:24-26 (KJV)
 * The LORD bless thee, and keep thee:
 * The LORD make his face shine upon thee, and be gracious unto thee:
 * The LORD lift up his countenance upon thee, and give thee peace.
 */

/*
 * Host unit test for the PIC disable frame and the byte retry limit.
 * The PIC frame has no checksum: 0x55 0xAA 0x15 0x00.
 */

#include <stdint.h>
#include <stdio.h>
#include <string.h>

size_t pic_disable_frame(uint8_t *out, size_t out_len);

static int fails = 0;
static int checks = 0;

static void expect(int ok, const char *msg)
{
    checks++;
    if (!ok) {
        fails++;
        printf("FAIL: %s\n", msg);
    }
}

/* Same retry rule as the guard: up to BYTE_ATTEMPTS tries, stop on success. */
static int tries_until_success(int failures_before_success, int attempts)
{
    int attempt;
    int tries = 0;
    for (attempt = 0; attempt < attempts; attempt++) {
        tries++;
        if (attempt >= failures_before_success) {
            return tries;
        }
    }
    return -tries;
}

int main(void)
{
    uint8_t buf[8];
    uint8_t small[3];
    size_t n;

    memset(buf, 0, sizeof(buf));
    n = pic_disable_frame(buf, sizeof(buf));
    expect(n == 4, "disable frame length is 4");
    expect(buf[0] == 0x55 && buf[1] == 0xaa && buf[2] == 0x15 && buf[3] == 0x00,
           "disable frame is 55 AA 15 00");
    expect(buf[4] == 0, "frame does not add a checksum byte");

    n = pic_disable_frame(small, sizeof(small));
    expect(n == 0, "short buffer is rejected");
    n = pic_disable_frame(NULL, 4);
    expect(n == 0, "null buffer is rejected");

    expect(tries_until_success(0, 5) == 1, "success on first try");
    expect(tries_until_success(3, 5) == 4, "success after three failures");
    expect(tries_until_success(5, 5) == -5, "gives up after five failures");

    printf("checks: %d, failures: %d\n", checks, fails);
    if (fails == 0) {
        printf("RESULT PASSED\n");
        return 0;
    }
    printf("RESULT FAILED\n");
    return 1;
}
