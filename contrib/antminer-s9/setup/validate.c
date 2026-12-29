/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 * Input parsing and credential validation for first-boot setup.
 */
#include "setup.h"
#include <errno.h>
#include <sys/random.h>
#include <stdint.h>
#include <ctype.h>

void wipe(void *p, size_t n) {
    volatile unsigned char *v = p;
    while (n--) *v++ = 0;
}

int random_bytes(void *out, size_t len) {
    unsigned char *p = out;
    while (len) {
        ssize_t n = getrandom(p, len, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return -1;
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

/* Compare all bytes, including when one input has a different length. */
int constant_equal(const char *a, const char *b, size_t n) {
    unsigned char diff = (unsigned char)(strlen(a) != n);
    size_t bl = strlen(b);
    diff |= (unsigned char)(bl != n);
    for (size_t i = 0; i < n; i++) {
        unsigned char x = i < strlen(a) ? (unsigned char)a[i] : 0;
        unsigned char y = i < bl ? (unsigned char)b[i] : 0;
        diff |= x ^ y;
    }
    return diff == 0;
}

static int b64(unsigned char c) {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;
}

/* Decode canonical, padded base64. */
static int unbase64(const char *s, size_t n, unsigned char *out, size_t cap) {
    if (!n || n % 4 || n / 4 * 3 > cap + 2) return -1;
    size_t o = 0;
    for (size_t i = 0; i < n; i += 4) {
        int v[4], pad = 0;
        for (int j = 0; j < 4; j++) {
            if (s[i+j] == '=' && j >= 2 && i + 4 == n) {
                v[j] = 0;
                pad++;
            } else {
                if (pad || (v[j] = b64((unsigned char)s[i+j])) < 0) return -1;
                v[j] = b64((unsigned char)s[i+j]);
            }
        }
        unsigned int x = (unsigned)v[0] << 18 | (unsigned)v[1] << 12 |
                         (unsigned)v[2] << 6 | (unsigned)v[3];
        if ((pad == 1 && (v[2] & 3)) || (pad == 2 && (v[1] & 15))) return -1;
        size_t count = (size_t)(3 - pad);
        if (o + count > cap) return -1;
        out[o++] = (unsigned char)(x >> 16);
        if (count > 1) out[o++] = (unsigned char)(x >> 8);
        if (count > 2) out[o++] = (unsigned char)x;
    }
    return (int)o;
}

struct reader { const unsigned char *p; size_t n; };

/* Read one length-prefixed SSH field. */
static int field(struct reader *r, const unsigned char **p, size_t *n) {
    if (r->n < 4) return 0;
    size_t len = (size_t)r->p[0] << 24 | (size_t)r->p[1] << 16 |
                 (size_t)r->p[2] << 8 | r->p[3];
    r->p += 4;
    r->n -= 4;
    if (len > r->n) return 0;
    *p = r->p;
    *n = len;
    r->p += len;
    r->n -= len;
    return 1;
}

static int field_is(struct reader *r, const char *want) {
    const unsigned char *p;
    size_t n;
    return field(r, &p, &n) && n == strlen(want) && !memcmp(p, want, n);
}

/* Accept one plain OpenSSH public key. Options and multiple keys are rejected.
 * The output drops the comment, so only the type and encoded key are stored. */
int validate_key(const char *line, char *out, size_t cap) {
    while (*line == ' ' || *line == '\t') line++;
    for (const unsigned char *c = (const unsigned char *)line; *c; c++)
        if (*c < 32 && *c != '\t') return 0;
    if (strlen(line) > 3000) return 0;

    const char *sp = strchr(line, ' ');
    if (!sp) return 0;
    size_t tl = (size_t)(sp - line);
    char type[32];
    if (!tl || tl >= sizeof(type)) return 0;
    memcpy(type, line, tl);
    type[tl] = 0;

    const char *key = sp + 1;
    size_t kl = strcspn(key, " \t");
    if (!kl || (key[kl] && key[kl] != ' ' && key[kl] != '\t')) return 0;

    unsigned char blob[2048];
    int len = unbase64(key, kl, blob, sizeof(blob));
    if (len <= 0) return 0;
    struct reader r = {blob, (size_t)len};
    if (!field_is(&r, type)) return 0;

    const unsigned char *p, *q;
    size_t n, m;
    if (!strcmp(type, "ssh-ed25519")) {
        if (!field(&r, &p, &n) || n != 32) return 0;
    } else if (!strcmp(type, "ssh-rsa")) {
        if (!field(&r, &p, &n) || !field(&r, &q, &m) || !n || !m) return 0;
        if ((p[0] & 0x80) || (q[0] & 0x80)) return 0;
        /* Canonical positive mpints have no unnecessary leading zero. */
        if ((p[0] == 0 && (n == 1 || !(p[1] & 0x80))) ||
            (q[0] == 0 && (m == 1 || !(q[1] & 0x80)))) return 0;
        if (p[0] == 0) { p++; n--; }
        if (n > 8) return 0;
        uint64_t e = 0;
        for (size_t i = 0; i < n; i++) e = e << 8 | p[i];
        if (e < 3 || !(e & 1)) return 0;
        if (q[0] == 0) { q++; m--; }
        size_t bits = (m - 1) * 8;
        for (unsigned int x = q[0]; x; x >>= 1) bits++;
        if (bits < 2048 || bits > 16384 || !(q[m-1] & 1)) return 0;
    } else if (!strncmp(type, "ecdsa-sha2-", 11)) {
        const char *curve = type + 11;
        size_t point;
        if (!strcmp(curve, "nistp256")) point = 65;
        else if (!strcmp(curve, "nistp384")) point = 97;
        else if (!strcmp(curve, "nistp521")) point = 133;
        else return 0;
        if (!field_is(&r, curve) || !field(&r, &p, &n)) return 0;
        if (n != point || p[0] != 4) return 0; /* uncompressed public point */
    } else return 0;

    if (r.n || tl + 1 + kl + 1 > cap) return 0;
    memcpy(out, line, tl + 1 + kl);
    out[tl + 1 + kl] = 0;
    return 1;
}

/* Passwords: at least 12 UTF-8 characters, at most 128 bytes, no controls. */
int valid_password(const char *password) {
    size_t n = strlen(password), chars = 0;
    if (n > 128) return 0;
    for (size_t i = 0; i < n;) {
        unsigned char c = (unsigned char)password[i++];
        if (c < 0x20 || c == 0x7f) return 0;
        if (c >= 0x80) {
            int extra;
            unsigned int cp, min;
            if (c >= 0xc2 && c <= 0xdf) { extra = 1; cp = c & 31; min = 0x80; }
            else if (c >= 0xe0 && c <= 0xef) { extra = 2; cp = c & 15; min = 0x800; }
            else if (c >= 0xf0 && c <= 0xf4) { extra = 3; cp = c & 7; min = 0x10000; }
            else return 0;
            while (extra--) {
                if (i >= n) return 0;
                unsigned char d = (unsigned char)password[i++];
                if ((d & 0xc0) != 0x80) return 0;
                cp = cp << 6 | (d & 63);
            }
            if (cp < min || cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) return 0;
        }
        chars++;
    }
    return chars >= 12;
}

static int hex(unsigned char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

/* Decode an application/x-www-form-urlencoded body in place.
 * fields: 0 code, 1 ssh_key, 2 password, 3 confirm. */
int decode_form(char *body, char **fields) {
    static const char *names[] = {"code", "ssh_key", "password", "confirm"};
    for (int i = 0; i < 4; i++) fields[i] = NULL;
    char *p = body;
    while (*p) {
        char *end = strchr(p, '&');
        if (end) *end = 0;
        char *eq = strchr(p, '=');
        if (!eq) return 0;
        *eq = 0;
        int idx = -1;
        for (int i = 0; i < 4; i++) if (!strcmp(p, names[i])) idx = i;
        if (idx < 0 || fields[idx]) return 0;
        char *src = eq + 1, *dst = eq + 1;
        while (*src) {
            int c = (unsigned char)*src++;
            if (c == '+') c = ' ';
            else if (c == '%') {
                int h = hex((unsigned char)src[0]);
                int l = h < 0 ? -1 : hex((unsigned char)src[1]);
                if (h < 0 || l < 0) return 0;
                c = h * 16 + l;
                src += 2;
            }
            if (c == 0) return 0;
            *dst++ = (char)c;
        }
        *dst = 0;
        fields[idx] = eq + 1;
        if (!end) break;
        p = end + 1;
    }
    for (int i = 0; i < 4; i++) if (!fields[i]) return 0;
    return 1;
}
