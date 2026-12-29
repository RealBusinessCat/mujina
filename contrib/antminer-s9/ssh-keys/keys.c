/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 * Import and merge SSH public keys.
 */
#include "keys.h"
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <syslog.h>
#include <limits.h>

const char *setup_root = "";

/* Build a path below the system root (or the unit test's temporary root). */
char *P(char *out, const char *path) {
    snprintf(out, PATH_MAX, "%s%s", setup_root, path);
    return out;
}
#define PATHBUF char path[PATH_MAX]

/* Read a regular file without following symlinks. */
int read_file(const char *name, char *buf, size_t cap, size_t *len) {
    PATHBUF;
    int fd = open(P(path, name), O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK);
    if (fd < 0) return errno == ENOENT ? -2 : -1;
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size < 0 || (size_t)st.st_size >= cap) {
        close(fd);
        return -1;
    }
    size_t n = 0;
    while (n < cap - 1) {
        ssize_t r = read(fd, buf + n, cap - 1 - n);
        if (r < 0 && errno == EINTR) continue;
        if (r < 0) { close(fd); return -1; }
        if (!r) break;
        n += (size_t)r;
    }
    close(fd);
    if (memchr(buf, 0, n)) return -1;
    buf[n] = 0;
    if (len) *len = n;
    return 0;
}

/* Replace a file atomically with mode 0600. */
int write_file(const char *name, const char *data) {
    PATHBUF;
    char tmp[PATH_MAX];
    struct stat st;
    P(path, name);
    if (lstat(path, &st) == 0 && !S_ISREG(st.st_mode)) return -1;
    if (snprintf(tmp, sizeof(tmp), "%s.tmpXXXXXX", path) >= (int)sizeof(tmp)) return -1;
    int fd = mkstemp(tmp);
    if (fd < 0) return -1;
    size_t n = strlen(data), off = 0;
    int ok = fchmod(fd, 0600) == 0;
    while (ok && off < n) {
        ssize_t w = write(fd, data + off, n - off);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) ok = 0;
        else off += (size_t)w;
    }
    if (ok && fsync(fd)) ok = 0;
    if (close(fd)) ok = 0;
    if (ok && rename(tmp, path)) ok = 0;
    if (!ok) unlink(tmp);
    return ok ? 0 : -1;
}

/* Collect valid normalized keys, skipping and logging invalid lines.
 * Append without duplicates. */
static int collect(const char *name, char *keys, size_t cap, int report) {
    char data[KEY_FILE_MAX];
    int rc = read_file(name, data, sizeof(data), NULL);
    if (rc == -2) return 0;
    if (rc) {
        if (report) syslog(LOG_WARNING, "Ignored unreadable or oversized SSH key file %s", name);
        return 0;
    }
    char *p = data;
    if (!strncmp(p, "\xef\xbb\xbf", 3)) p += 3;
    int line_no = 0, count = 0;
    while (*p) {
        char *end = strchr(p, '\n');
        char *next = end ? end + 1 : p + strlen(p);
        if (end) *end = 0;
        line_no++;
        size_t n = strlen(p);
        if (n && p[n-1] == '\r') p[n-1] = 0;
        while (*p == ' ' || *p == '\t') p++;
        if (*p && *p != '#') {
            char key[3100];
            if (!validate_key(p, key, sizeof(key))) {
                if (report) syslog(LOG_WARNING, "Ignored invalid SSH public key in %s at line %d", name, line_no);
            } else {
                size_t kl = strlen(key);
                int duplicate = 0;
                for (char *q = keys; (q = strstr(q, key)); q += kl) {
                    if ((q == keys || q[-1] == '\n') && q[kl] == '\n') { duplicate = 1; break; }
                }
                if (!duplicate) {
                    size_t used = strlen(keys);
                    if (used + kl + 2 > cap) {
                        if (report) syslog(LOG_WARNING, "Ignored SSH public key in %s at line %d: too many keys", name, line_no);
                    } else {
                        memcpy(keys + used, key, kl);
                        keys[used + kl] = '\n';
                        keys[used + kl + 1] = 0;
                        count++;
                    }
                } else count++;
            }
        }
        p = next;
    }
    return count;
}

/* Merge keys placed on the boot partition with keys already installed. */
int merged_keys(char *keys, size_t cap, const char *boot_keys, const char *installed_keys) {
    keys[0] = 0;
    collect(boot_keys, keys, cap, 1);
    collect(installed_keys, keys, cap, 0);
    return keys[0] != 0;
}

static int ensure_dropbear(void) {
    PATHBUF;
    P(path, "/etc/dropbear");
    if (mkdir(path, 0700) && errno != EEXIST) return -1;
    struct stat st;
    if (lstat(path, &st) || !S_ISDIR(st.st_mode)) return -1;
    return chmod(path, 0700);
}

int save_keys(const char *keys) {
    if (ensure_dropbear()) return -1;
    return write_file("/etc/dropbear/authorized_keys", keys);
}

/* Import valid keys from the boot partition, as RC2 did.
 * If there are no valid keys, leave any previously installed keys unchanged. */
static int import_keys(void) {
    char keys[KEY_FILE_MAX] = "", previous[KEY_FILE_MAX] = "";
    int count = collect("/boot/authorized_keys", keys, sizeof(keys), 1);
    if (count) {
        int rc = read_file("/etc/dropbear/authorized_keys", previous, sizeof(previous), NULL);
        if (rc || strcmp(previous, keys)) {
            if (save_keys(keys)) return -1;
        }
    }
    return 0;
}

int main(int argc, char **argv) {
    umask(0077);
    openlog("mujina-s9-keys", LOG_PID, LOG_AUTHPRIV);
#ifdef KEYS_TEST
    /* Test-only path redirection is not compiled into the image. */
    const char *root = getenv("MUJINA_KEYS_TEST_ROOT");
    if (!root) return 2;
    setup_root = root;
#endif
    if (argc == 2 && !strcmp(argv[1], "--import"))
        return import_keys() ? 1 : 0;
    if ((argc == 2 || argc == 4) && !strcmp(argv[1], "--merge-keys")) {
        char keys[KEY_FILE_MAX];
        if (argc == 4) merged_keys(keys, sizeof(keys), argv[2], argv[3]);
        else merged_keys(keys, sizeof(keys), "/boot/authorized_keys", "/etc/dropbear/authorized_keys");
        fputs(keys, stdout);
        return 0;
    }
    return 2;
}
