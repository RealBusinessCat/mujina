/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 *
 * This program is free software: you can redistribute it and/or modify it
 * under the terms of the GNU General Public License as published by the
 * Free Software Foundation, either version 3 of the License, or (at your
 * option) any later version.
 */

/* Numbers 6:24-26 (KJV)
 * The LORD bless thee, and keep thee:
 * The LORD make his face shine upon thee, and be gracious unto thee:
 * The LORD lift up his countenance upon thee, and give thee peace.
 */

/*
 * mujina-s9-guard: small supervisor for mujina-minerd on the Antminer S9.
 *
 * procd starts this program. It starts mujina-minerd as a child and then
 * blocks in waitpid(). It does not read the fan controller or the hashboard
 * cores while the child is running.
 *
 * If the child dies abnormally (crash, kill -9, non-zero exit), the guard
 * turns the three hashboard DC-DC converters off through the PICs on
 * /dev/i2c-0 and sets the fans to 100 %.
 *
 * If procd sends SIGTERM (service stop), the guard forwards SIGTERM and
 * waits for the child. If the child does not exit in time, the guard kills
 * it and runs the same safety trip.
 *
 * PIC protocol, from the miner driver:
 *   address of connector JN is 0x50 + N - 1, so J6, J7, J8 are 0x55, 0x56, 0x57
 *   frame is 0x55 0xAA <command> <data...>, with no length byte and no checksum
 *   disable DC-DC is command 0x15 with data 0x00
 *   each byte is its own I2C write
 *
 * Fan controller, from the miner driver:
 *   UIO device named "fan-control"
 *   PWM duty cycle in percent at offset 0x10
 *   100 % is the value 100
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <syslog.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define MINERD_PATH "/usr/bin/mujina-minerd"
#define I2C_PATH "/dev/i2c-0"
#define UIO_SYSFS "/sys/class/uio"
#define FAN_UIO_NAME "fan-control"

/* linux/i2c-dev.h */
#define I2C_SLAVE 0x0703

#define PIC_ADDR_J6 0x55
#define PIC_ADDR_J7 0x56
#define PIC_ADDR_J8 0x57
#define PIC_DISABLE_LEN 4

#define FAN_PWM_OFFSET 0x10
#define FAN_PWM_FULL 100u

#define BYTE_ATTEMPTS 5
#define BYTE_BACKOFF_MS 10
#define STOP_WAIT_MS 15000

static volatile sig_atomic_t got_stop = 0;
static volatile sig_atomic_t child_pid_for_signal = 0;

static void on_stop(int sig)
{
    pid_t child = (pid_t)child_pid_for_signal;
    (void)sig;
    got_stop = 1;
    if (child > 0) {
        kill(child, SIGTERM);
    }
}

/* UTC time text, fixed size, no allocation. */
static void utc_now(char *buf, size_t len)
{
    time_t now = time(NULL);
    struct tm tm;
    if (len == 0) {
        return;
    }
    buf[0] = '\0';
    if (gmtime_r(&now, &tm) == NULL) {
        return;
    }
    if (strftime(buf, len, "%Y-%m-%dT%H:%M:%SZ", &tm) == 0) {
        buf[0] = '\0';
    }
}

static void log_utc(int priority, const char *fmt, ...)
{
    char when[32];
    char msg[256];
    va_list ap;
    utc_now(when, sizeof(when));
    va_start(ap, fmt);
    vsnprintf(msg, sizeof(msg), fmt, ap);
    va_end(ap);
    syslog(priority, "%s %s", when, msg);
}

/* Disable frame: 55 AA 15 00. Returns length, or 0 if the buffer is too small. */
#ifndef GUARD_UNIT_TEST
static
#endif
size_t pic_disable_frame(uint8_t *out, size_t out_len)
{
    static const uint8_t frame[PIC_DISABLE_LEN] = { 0x55, 0xaa, 0x15, 0x00 };
    if (out == NULL || out_len < PIC_DISABLE_LEN) {
        return 0;
    }
    memcpy(out, frame, PIC_DISABLE_LEN);
    return PIC_DISABLE_LEN;
}

static void sleep_ms(int ms)
{
    struct timespec ts;
    if (ms <= 0) {
        return;
    }
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (long)(ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}

/* Write one byte as its own I2C transaction, with a few short retries. */
static int i2c_write_byte(int fd, uint8_t addr, uint8_t byte)
{
    int attempt;
    if (ioctl(fd, I2C_SLAVE, (unsigned long)addr) < 0) {
        return -1;
    }
    for (attempt = 0; attempt < BYTE_ATTEMPTS; attempt++) {
        ssize_t n = write(fd, &byte, 1);
        if (n == 1) {
            return 0;
        }
        sleep_ms(BYTE_BACKOFF_MS);
    }
    return -1;
}

static int pic_disable_one(int fd, uint8_t addr)
{
    uint8_t frame[PIC_DISABLE_LEN];
    size_t len = pic_disable_frame(frame, sizeof(frame));
    size_t i;
    if (len != PIC_DISABLE_LEN) {
        return -1;
    }
    for (i = 0; i < len; i++) {
        if (i2c_write_byte(fd, addr, frame[i]) != 0) {
            return -1;
        }
    }
    return 0;
}

static int pic_disable_all(void)
{
    static const uint8_t addrs[3] = { PIC_ADDR_J6, PIC_ADDR_J7, PIC_ADDR_J8 };
    int fd;
    int i;
    int failed = 0;
    fd = open(I2C_PATH, O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        log_utc(LOG_CRIT, "cannot open %s: %s", I2C_PATH, strerror(errno));
        return -1;
    }
    for (i = 0; i < 3; i++) {
        if (pic_disable_one(fd, addrs[i]) != 0) {
            failed++;
            log_utc(LOG_CRIT, "PIC disable failed for address 0x%02x", addrs[i]);
        }
    }
    close(fd);
    return failed == 0 ? 0 : -1;
}

/* Find /dev/uioN whose sysfs name is fan-control. */
static int open_fan_uio(void)
{
    int index;
    for (index = 0; index < 32; index++) {
        char name_path[64];
        char dev_path[32];
        char name[64];
        int nfd;
        ssize_t n;
        snprintf(name_path, sizeof(name_path), "%s/uio%d/name", UIO_SYSFS, index);
        nfd = open(name_path, O_RDONLY | O_CLOEXEC);
        if (nfd < 0) {
            continue;
        }
        n = read(nfd, name, sizeof(name) - 1);
        close(nfd);
        if (n <= 0) {
            continue;
        }
        name[n] = '\0';
        if (name[n - 1] == '\n') {
            name[n - 1] = '\0';
        }
        if (strcmp(name, FAN_UIO_NAME) != 0) {
            continue;
        }
        snprintf(dev_path, sizeof(dev_path), "/dev/uio%d", index);
        return open(dev_path, O_RDWR | O_CLOEXEC);
    }
    return -1;
}

static int fans_full(void)
{
    int fd = open_fan_uio();
    void *map;
    volatile uint32_t *pwm;
    if (fd < 0) {
        log_utc(LOG_CRIT, "fan-control UIO device not found");
        return -1;
    }
    map = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    if (map == MAP_FAILED) {
        log_utc(LOG_CRIT, "cannot map fan-control: %s", strerror(errno));
        return -1;
    }
    pwm = (volatile uint32_t *)((char *)map + FAN_PWM_OFFSET);
    *pwm = FAN_PWM_FULL;
    munmap(map, 4096);
    return 0;
}

/* Called only after the child has been reaped. */
static void safety_trip(const char *why)
{
    int pic_rc;
    int fan_rc;
    pic_rc = pic_disable_all();
    fan_rc = fans_full();
    log_utc(LOG_CRIT,
            "safety trip after %s: PIC DC-DC disable %s, fans 100%% %s",
            why,
            pic_rc == 0 ? "sent" : "failed",
            fan_rc == 0 ? "written" : "failed");
}

static int install_signals(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_stop;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = 0; /* allow waitpid to return EINTR */
    if (sigaction(SIGTERM, &sa, NULL) != 0) {
        return -1;
    }
    if (sigaction(SIGINT, &sa, NULL) != 0) {
        return -1;
    }
    return 0;
}

/* Wait until the child is reaped, or until timeout_ms if timeout_ms >= 0.
 * Returns the child pid when reaped, 0 on timeout, -1 on error.
 */
static pid_t wait_child(pid_t child, int timeout_ms, int *status)
{
    int waited = 0;
    for (;;) {
        pid_t r = waitpid(child, status, timeout_ms < 0 ? 0 : WNOHANG);
        if (r == child) {
            return child;
        }
        if (r < 0 && errno != EINTR) {
            return -1;
        }
        if (timeout_ms < 0) {
            continue; /* EINTR while blocking */
        }
        if (waited >= timeout_ms) {
            return 0;
        }
        sleep_ms(50);
        waited += 50;
    }
}

#ifndef GUARD_UNIT_TEST
int main(int argc, char **argv)
{
    pid_t child;
    int status = 0;
    pid_t reaped;

    (void)argc;
    openlog("mujina-s9-guard", LOG_PID, LOG_DAEMON);
    if (install_signals() != 0) {
        log_utc(LOG_CRIT, "cannot install signal handlers");
        return 1;
    }

    child = fork();
    if (child < 0) {
        log_utc(LOG_CRIT, "fork failed: %s", strerror(errno));
        return 1;
    }
    if (child == 0) {
        /* If the guard dies, the kernel kills this child too. */
        prctl(PR_SET_PDEATHSIG, SIGKILL);
        if (getppid() == 1) {
            _exit(127);
        }
        if (argv != NULL && argv[0] != NULL) {
            argv[0] = (char *)MINERD_PATH;
        }
        execv(MINERD_PATH, argv);
        _exit(127);
    }

    child_pid_for_signal = (sig_atomic_t)child;
    if (got_stop) {
        kill(child, SIGTERM);
    }

    /* Block until the child exits. A stop signal interrupts the wait. */
    for (;;) {
        reaped = waitpid(child, &status, 0);
        if (reaped == child) {
            break;
        }
        if (reaped < 0 && errno == EINTR && got_stop) {
            reaped = wait_child(child, STOP_WAIT_MS, &status);
            break;
        }
        if (reaped < 0 && errno != EINTR) {
            break;
        }
    }

    if (got_stop && reaped == 0) {
        kill(child, SIGKILL);
        reaped = wait_child(child, 2000, &status);
        if (reaped == child) {
            safety_trip("stop timeout");
        }
        return 1;
    }

    if (reaped != child) {
        log_utc(LOG_CRIT, "waitpid failed: %s", strerror(errno));
        return 1;
    }

    if (got_stop) {
        log_utc(LOG_NOTICE, "clean stop of mujina-minerd");
        return 0;
    }

    if (WIFEXITED(status) && WEXITSTATUS(status) == 0) {
        log_utc(LOG_NOTICE, "mujina-minerd exited with status 0");
        return 0;
    }

    if (WIFSIGNALED(status)) {
        char why[64];
        snprintf(why, sizeof(why), "signal %d", WTERMSIG(status));
        safety_trip(why);
    } else if (WIFEXITED(status)) {
        char why[64];
        snprintf(why, sizeof(why), "exit status %d", WEXITSTATUS(status));
        safety_trip(why);
    } else {
        safety_trip("abnormal exit");
    }

    /* Stay alive so procd does not start the miner again after a crash.
     * A later service stop sends SIGTERM and ends this wait.
     */
    while (!got_stop) {
        pause();
    }
    log_utc(LOG_NOTICE, "guard stopped after safety trip");
    return 0;
}
#endif
