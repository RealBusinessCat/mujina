/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 * Import and merge SSH public keys.
 */
/*
 * Numbers 6:24-26 (KJV)
 * The LORD bless thee, and keep thee:
 * The LORD make his face shine upon thee, and be gracious unto thee:
 * The LORD lift up his countenance upon thee, and give thee peace.
 */
#include "keys.h"
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <syslog.h>
#include <limits.h>
#include <crypt.h>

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
    /* Refuse a file that grew while it was being read; never use a truncated copy. */
    if (n == cap - 1) {
        char extra;
        ssize_t r;
        do { r = read(fd, &extra, 1); } while (r < 0 && errno == EINTR);
        if (r != 0) { close(fd); return -1; }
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

/* Does the installed file already contain this key?
 * Check tokens so comments, restricted entries and CRLF lines also match.
 * Keeping a restricted existing entry prevents the SD file from removing its restrictions. */
static int contains_key(const char *keys, const char *key) {
    const char *blob = strchr(key, ' ') + 1;
    size_t n = strlen(blob);
    for (const char *q = keys; (q = strstr(q, blob)); q += n) {
        int start = q == keys || q[-1] == ' ' || q[-1] == '\t' || q[-1] == '\n';
        char end = q[n];
        if (start && (!end || end == ' ' || end == '\t' || end == '\r' || end == '\n'))
            return 1;
    }
    return 0;
}

/* Append valid SD keys without changing anything already in the output. */
static int collect(const char *name, char *keys, size_t cap) {
    static char data[KEY_FILE_MAX];
    int rc = read_file(name, data, sizeof(data), NULL);
    if (rc == -2) return 0;
    if (rc) {
        syslog(LOG_WARNING, "Ignored unreadable or oversized SSH key file %s", name);
        return 0;
    }
    char *p = data;
    if (!strncmp(p, "\xef\xbb\xbf", 3)) p += 3;
    int line_no = 0;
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
                syslog(LOG_WARNING, "Ignored invalid SSH public key in %s at line %d", name, line_no);
            } else if (!contains_key(keys, key)) {
                size_t used = strlen(keys), kl = strlen(key);
                size_t separator = used && keys[used - 1] != '\n';
                if (used + separator + kl + 2 > cap) {
                    syslog(LOG_WARNING, "Cannot add SSH public key in %s at line %d: too many keys", name, line_no);
                    return -1;
                }
                if (separator) keys[used++] = '\n';
                memcpy(keys + used, key, kl);
                keys[used + kl] = '\n';
                keys[used + kl + 1] = 0;
            }
        }
        p = next;
    }
    return 0;
}

/* Preserve the installed file exactly and append new valid SD keys. */
static int merged_keys(char *keys, size_t cap, const char *boot_keys, const char *installed_keys) {
    keys[0] = 0;
    int rc = read_file(installed_keys, keys, cap, NULL);
    if (rc && rc != -2) {
        syslog(LOG_WARNING, "Cannot read installed SSH keys %s; leaving them unchanged", installed_keys);
        return -1;
    }
    return collect(boot_keys, keys, cap);
}

static int ensure_dropbear(void) {
    PATHBUF;
    P(path, "/etc/dropbear");
    if (mkdir(path, 0700) && errno != EEXIST) return -1;
    struct stat st;
    if (lstat(path, &st) || !S_ISDIR(st.st_mode)) return -1;
    return chmod(path, 0700);
}

/* Run on every boot. Keys added later over SSH remain installed. */
static int import_keys(char *keys, size_t cap) {
    static char previous[MERGED_KEYS_MAX];
    int rc = read_file("/etc/dropbear/authorized_keys", previous, sizeof(previous), NULL);
    if (rc && rc != -2) return -1;
    if (rc == -2) previous[0] = 0;
    strcpy(keys, previous);
    if (collect("/boot/authorized_keys", keys, cap)) return -1;
    if (!strcmp(previous, keys)) return 0;
    if (ensure_dropbear()) return -1;
    return write_file("/etc/dropbear/authorized_keys", keys);
}

/* Check the stored root password: 0 = default, 1 = not default, 2 = error.
 * crypt() uses the algorithm and salt stored in that hash. */
static int check_default_password(void) {
    char shadow[16384];
    if (read_file("/etc/shadow", shadow, sizeof(shadow), NULL)) return 2;
    for (char *line = shadow; line && *line;) {
        char *next = strchr(line, '\n');
        if (next) *next++ = 0;
        if (!strncmp(line, "root:", 5)) {
            char *hash = line + 5;
            char *end = strchr(hash, ':');
            if (!end) return 2;
            *end = 0;
            /* Locked or empty accounts cannot use the default password. */
            if (!*hash || *hash == '!' || *hash == '*' || !strcmp(hash, "x")) return 1;
            char *calculated = crypt("root", hash);
            /* Some crypt libraries return *0 or *1 instead of NULL on failure. */
            if (!calculated || calculated[0] == '*') return 2;
            return !strcmp(calculated, hash) ? 0 : 1;
        }
        line = next;
    }
    return 2;
}

int main(int argc, char **argv) {
    static char keys[MERGED_KEYS_MAX];
    umask(0077);
    openlog("mujina-s9-keys", LOG_PID, LOG_AUTHPRIV);
#ifdef KEYS_TEST
    /* Test-only path redirection is not compiled into the image. */
    const char *root = getenv("MUJINA_KEYS_TEST_ROOT");
    if (!root) return 2;
    setup_root = root;
#endif
    if (argc == 2 && !strcmp(argv[1], "--check-default-password"))
        return check_default_password();
    if (argc == 2 && !strcmp(argv[1], "--import"))
        return import_keys(keys, sizeof(keys)) ? 1 : 0;
    if ((argc == 2 || argc == 4) && !strcmp(argv[1], "--merge-keys")) {
        int rc;
        if (argc == 4) rc = merged_keys(keys, sizeof(keys), argv[2], argv[3]);
        else rc = merged_keys(keys, sizeof(keys), "/boot/authorized_keys", "/etc/dropbear/authorized_keys");
        if (rc) return 1;
        return fputs(keys, stdout) == EOF ? 1 : 0;
    }
    return 2;
}
