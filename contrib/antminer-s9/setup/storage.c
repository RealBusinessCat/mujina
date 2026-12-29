/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 * Persistent credentials and SSH key import for first-boot setup.
 */
#include "setup.h"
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

static int has(const char *name) {
    PATHBUF;
    struct stat st;
    return lstat(P(path, name), &st) == 0;
}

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

int remove_code(void) {
    PATHBUF;
    if (unlink(P(path, "/boot/setup-code.txt")) == 0 || errno == ENOENT) return 0;
    return -1;
}

static int nonempty(const char *name) {
    PATHBUF;
    struct stat st;
    return lstat(P(path, name), &st) == 0 && S_ISREG(st.st_mode) && st.st_size > 0;
}

/* Return the root password field from /etc/shadow. */
int root_hash(char *out, size_t cap) {
    char shadow[16384];
    if (read_file("/etc/shadow", shadow, sizeof(shadow), NULL)) return -1;
    int found = 0;
    char *save = NULL;
    for (char *line = strtok_r(shadow, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
        if (strncmp(line, "root:", 5)) continue;
        char *end = strchr(line + 5, ':');
        if (!end || (size_t)(end - line - 5) >= cap || found) { wipe(shadow, sizeof(shadow)); return -1; }
        memcpy(out, line + 5, (size_t)(end - line - 5));
        out[end - line - 5] = 0;
        found = 1;
    }
    wipe(shadow, sizeof(shadow));
    return found ? 0 : -1;
}

int password_is_set(const char *h) {
    return h[0] && h[0] != '!' && h[0] != '*' && strcmp(h, "x");
}

int set_root_hash(const char *hash) {
    char shadow[16384], out[16384];
    if (read_file("/etc/shadow", shadow, sizeof(shadow), NULL)) return -1;
    size_t used = 0;
    int found = 0, result = 0;
    out[0] = 0;
    char *p = shadow;
    while (*p) {
        char *end = strchr(p, '\n');
        size_t n = end ? (size_t)(end - p) : strlen(p);
        char saved = p[n];
        p[n] = 0;
        int w;
        if (!strncmp(p, "root:", 5)) {
            char *rest = strchr(p + 5, ':');
            if (!rest) { result = -1; break; }
            found++;
            w = snprintf(out + used, sizeof(out) - used, "root:%s%s\n", hash, rest);
        } else {
            w = snprintf(out + used, sizeof(out) - used, "%s\n", p);
        }
        if (w < 0 || (size_t)w >= sizeof(out) - used) { result = -1; break; }
        used += (size_t)w;
        p += n;
        if (saved) p++;
    }
    if (!result && found != 1) result = -1;
    if (!result) result = write_file("/etc/shadow", out);
    wipe(shadow, sizeof(shadow));
    wipe(out, sizeof(out));
    return result;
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

/* Merge keys placed on the boot partition with keys installed by setup. */
int merged_keys(char *keys, size_t cap, const char *boot_keys, const char *installed_keys) {
    keys[0] = 0;
    collect(boot_keys, keys, cap, 1);
    collect(installed_keys, keys, cap, 0);
    return keys[0] != 0;
}

int mark_done(void) {
    if (write_file("/etc/mujina-setup-done", "done\n")) return -1;
    return remove_code();
}

int setup_done(void) {
    return has("/etc/mujina-setup-done");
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

/* Import valid keys from the boot partition.
 * 1 = imported or already configured, 0 = setup is still needed, -1 = error. */
int check_existing(int report) {
    char keys[KEY_FILE_MAX] = "", previous[KEY_FILE_MAX] = "";
    int count = collect("/boot/authorized_keys", keys, sizeof(keys), report);
    if (count) {
        int rc = read_file("/etc/dropbear/authorized_keys", previous, sizeof(previous), NULL);
        if (rc || strcmp(previous, keys)) {
            if (save_keys(keys)) return -1;
        }
    }
    char hash[512];
    if (root_hash(hash, sizeof(hash))) return -1;
    int configured = count || nonempty("/etc/dropbear/authorized_keys") || password_is_set(hash);
    wipe(hash, sizeof(hash));
    if (configured || setup_done()) {
        if (!setup_done()) {
            if (mark_done()) return -1;
            syslog(LOG_INFO, "First-boot setup completed using existing credentials");
        }
        if (remove_code()) return -1;
        return 1;
    }
    return 0;
}

/* Store credentials submitted through the web form. */
int save_setup(const char *key, const char *password) {
    char keys[3200] = "", hash[256] = "";
    if (password[0]) {
        static const char alphabet[] = "./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        unsigned char rnd[16];
        char salt[24] = "$6$";
        if (random_bytes(rnd, sizeof(rnd))) return -1;
        for (int i = 0; i < 16; i++) salt[3+i] = alphabet[rnd[i] & 63];
        strcpy(salt + 19, "$");
        struct crypt_data data;
        memset(&data, 0, sizeof(data));
        char *h = crypt_r(password, salt, &data);
        if (!h || strncmp(h, "$6$", 3) || strlen(h) >= sizeof(hash)) {
            wipe(&data, sizeof(data));
            return -1;
        }
        strcpy(hash, h);
        wipe(&data, sizeof(data));
    }

    int wrote_key = 0, result = 0;
    if (key[0]) {
        snprintf(keys, sizeof(keys), "%s\n", key);
        if (save_keys(keys)) result = -1;
        else {
            wrote_key = 1;
            /* Keep the boot partition copy consistent with the installed key. */
            if (write_file("/boot/authorized_keys", keys)) result = -1;
        }
    }
    if (!result && hash[0] && set_root_hash(hash)) result = -1;
    if (!result && write_file("/etc/mujina-setup-done", "done\n")) result = -1;

    if (result) {
        /* Undo a partial setup so the owner is not left with a half-saved state. */
        PATHBUF;
        if (wrote_key) {
            unlink(P(path, "/etc/dropbear/authorized_keys"));
            unlink(P(path, "/boot/authorized_keys"));
        }
        if (hash[0]) set_root_hash("!");
    } else {
        remove_code();
    }
    wipe(hash, sizeof(hash));
    return result;
}
