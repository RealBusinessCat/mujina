/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (C) 2026 RealBusinessCat and Mujina contributors
 * Temporary HTTP server for first-boot setup. It serves only the setup form.
 */
#include "setup.h"
#include <arpa/inet.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <syslog.h>
#include <time.h>
#include <unistd.h>
#include <limits.h>

#define SETUP_PORT 8081
#define MAX_TRIES 5
#define HEADER_MAX 4096

extern const char *setup_root;
char *P(char *out, const char *path);
int write_file(const char *name, const char *data);
int remove_code(void);
int merged_keys(char *keys, size_t cap, const char *boot_keys, const char *installed_keys);
int check_existing(int report);
int save_setup(const char *key, const char *password);

static volatile sig_atomic_t stopping;
static char code[CODE_LEN + 1];
static int tries;
static long long deadline;
static char last_keys[KEY_FILE_MAX];

static void on_signal(int sig) { (void)sig; stopping = 1; }

static long long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_BOOTTIME, &t);
    return (long long)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static long long remaining(void) { return deadline - now_ms(); }

/* Send a complete response. All messages are fixed text, never user input. */
static void respond(int fd, const char *status, const char *message, int form) {
    char body[4096], head[1600];
    int n = snprintf(body, sizeof(body),
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">"
        "<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">"
        "<title>Mujina S9 setup</title></head><body><h1>Mujina S9 setup</h1>%s%s"
        "</body></html>\n",
        message,
        form ?
        "<p>Enter the one-time code from the serial console or from setup-code.txt "
        "on the SD boot partition.</p>"
        "<form method=\"post\" action=\"/setup\">"
        "<p><label>Setup code<br><input name=\"code\" required autocomplete=\"off\" maxlength=\"12\"></label></p>"
        "<p><label>SSH public key (ed25519, RSA 2048 or larger, or ECDSA)<br>"
        "<textarea name=\"ssh_key\" rows=\"4\" cols=\"60\" maxlength=\"3000\"></textarea></label></p>"
        "<p><label>Serial console password (at least 12 characters)<br>"
        "<input type=\"password\" name=\"password\" minlength=\"12\" maxlength=\"128\" autocomplete=\"new-password\"></label></p>"
        "<p><label>Repeat password<br><input type=\"password\" name=\"confirm\" maxlength=\"128\" autocomplete=\"new-password\"></label></p>"
        "<p>Set an SSH key, a password, or both. SSH accepts only keys; "
        "the password is for the serial console.</p>"
        "<button type=\"submit\">Finish setup</button></form>" : "");
    if (n < 0 || (size_t)n >= sizeof(body)) return;
    int h = snprintf(head, sizeof(head),
        "HTTP/1.1 %s\r\n"
        "Content-Type: text/html; charset=utf-8\r\n"
        "Content-Length: %d\r\n"
        "Cache-Control: no-store\r\n"
        "Content-Security-Policy: default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'\r\n"
        "X-Content-Type-Options: nosniff\r\n"
        "X-Frame-Options: DENY\r\n"
        "Referrer-Policy: strict-origin-when-cross-origin\r\n"
        "Permissions-Policy: camera=(), microphone=(), geolocation=(), payment=(), usb=()\r\n"
        "Cross-Origin-Opener-Policy: same-origin\r\n"
        "Cross-Origin-Resource-Policy: same-origin\r\n"
        "Connection: close\r\n\r\n", status, n);
    struct { const char *p; size_t n; } parts[] = {{head, (size_t)h}, {body, (size_t)n}};
    long long end = now_ms() + 2000;
    for (int i = 0; i < 2; i++) {
        size_t off = 0;
        while (off < parts[i].n && now_ms() < end) {
            struct pollfd p = {fd, POLLOUT, 0};
            if (poll(&p, 1, 100) <= 0) continue;
            ssize_t w = send(fd, parts[i].p + off, parts[i].n - off, MSG_NOSIGNAL);
            if (w < 0 && (errno == EINTR || errno == EAGAIN)) continue;
            if (w <= 0) return;
            off += (size_t)w;
        }
    }
}

/* Accept only the miner's numeric addresses or its standard host names.
 * This prevents DNS rebinding attacks against the setup page. */
static int host_allowed(const char *host, int port) {
    char name[128];
    if (!host || strlen(host) >= sizeof(name)) return 0;
    strcpy(name, host);
    char *colon = strrchr(name, ':');
    if (colon) {
        char expected[8];
        snprintf(expected, sizeof(expected), "%d", port);
        if (strcmp(colon + 1, expected)) return 0;
        *colon = 0;
    } else if (port != 80) return 0;
    struct in_addr addr;
    if (inet_pton(AF_INET, name, &addr) == 1) return 1;
    return !strcasecmp(name, "mujina-s9") || !strcasecmp(name, "mujina-s9.local") ||
           !strcasecmp(name, "mujina-s9.lan");
}

/* Record one submission attempt before processing it. */
static void count_try(void) { tries++; }

static void form_error(int fd, const char *status, const char *message) {
    if (tries >= MAX_TRIES)
        respond(fd, status, "<p>Too many attempts. Setup is closed. Reboot the miner to get a new code.</p>", 0);
    else
        respond(fd, status, message, 1);
}

/* Handle one request. Returns 1 after successful setup. */
static int handle(int fd, int port, int listener) {
    char req[HEADER_MAX + MAX_BODY + 2];
    size_t used = 0, head_len = 0, body_len = 0;
    int parsed = 0, success = 0;
    long long end = now_ms() + 3000;

    while (!stopping) {
        long long left = end - now_ms();
        if (remaining() < left) left = remaining();
        if (left <= 0) goto out;
        req[used] = 0;
        if (!parsed) {
            char *sep = strstr(req, "\r\n\r\n");
            if (sep) {
                head_len = (size_t)(sep - req) + 4;
                if (head_len > HEADER_MAX) {
                    respond(fd, "431 Request Header Fields Too Large", "<p>Request headers are too large.</p>", 0);
                    goto out;
                }
                parsed = 1;
            }
        }
        if (parsed) break;
        if (used >= HEADER_MAX) {
            respond(fd, "431 Request Header Fields Too Large", "<p>Request headers are too large.</p>", 0);
            goto out;
        }
        struct pollfd p = {fd, POLLIN, 0};
        int pr = poll(&p, 1, left > 200 ? 200 : (int)left);
        if (pr < 0 && errno != EINTR) goto out;
        if (pr <= 0) continue;
        ssize_t r = recv(fd, req + used, HEADER_MAX - used, 0);
        if (r < 0 && (errno == EINTR || errno == EAGAIN)) continue;
        if (r <= 0) goto out;
        if (memchr(req + used, 0, (size_t)r)) {
            respond(fd, "400 Bad Request", "<p>Invalid request.</p>", 0);
            goto out;
        }
        used += (size_t)r;
    }
    if (!parsed) goto out;

    {
        char headers[HEADER_MAX + 1];
        memcpy(headers, req, head_len);
        headers[head_len] = 0;
        char *save = NULL;
        char *line = strtok_r(headers, "\n", &save);
        char method[16], target[128], version[16], extra;
        if (!line || sscanf(line, "%15s %127s %15s %c", method, target, version, &extra) != 3 ||
            (strcmp(version, "HTTP/1.1") && strcmp(version, "HTTP/1.0"))) {
            respond(fd, "400 Bad Request", "<p>Invalid request.</p>", 0);
            goto out;
        }

        char *host = NULL, *origin = NULL, *site = NULL, *type = NULL, *length = NULL;
        while ((line = strtok_r(NULL, "\n", &save))) {
            size_t n = strlen(line);
            if (!n || line[n-1] != '\r') {
                respond(fd, "400 Bad Request", "<p>Invalid request.</p>", 0);
                goto out;
            }
            line[n-1] = 0;
            if (!line[0]) break;
            char *colon = strchr(line, ':');
            if (!colon || colon == line || line[0] == ' ' || line[0] == '\t') {
                respond(fd, "400 Bad Request", "<p>Invalid request.</p>", 0);
                goto out;
            }
            *colon = 0;
            char *value = colon + 1;
            while (*value == ' ' || *value == '\t') value++;
            n = strlen(value);
            while (n && (value[n-1] == ' ' || value[n-1] == '\t')) value[--n] = 0;

            char **slot = NULL;
            if (!strcasecmp(line, "Host")) slot = &host;
            else if (!strcasecmp(line, "Origin")) slot = &origin;
            else if (!strcasecmp(line, "Sec-Fetch-Site")) slot = &site;
            else if (!strcasecmp(line, "Content-Type")) slot = &type;
            else if (!strcasecmp(line, "Content-Length")) slot = &length;
            else if (!strcasecmp(line, "Transfer-Encoding")) {
                respond(fd, "400 Bad Request", "<p>Unsupported request encoding.</p>", 0);
                goto out;
            }
            if (slot) {
                if (*slot) {
                    respond(fd, "400 Bad Request", "<p>Duplicate request header.</p>", 0);
                    goto out;
                }
                *slot = value;
            }
        }

        if (!host_allowed(host, port)) {
            respond(fd, "403 Forbidden", "<p>Use the miner's IP address to open setup.</p>", 0);
            goto out;
        }
        if (!strcmp(method, "GET") && !strcmp(target, "/")) {
            respond(fd, "200 OK", "", 1);
            goto out;
        }
        if (strcmp(target, "/setup") && strcmp(target, "/")) {
            respond(fd, "404 Not Found", "<p>Not found.</p>", 0);
            goto out;
        }
        if (strcmp(method, "POST") || strcmp(target, "/setup")) {
            respond(fd, "405 Method Not Allowed", "<p>Method not allowed.</p>", 0);
            goto out;
        }

        char expected[160];
        snprintf(expected, sizeof(expected), "http://%s", host);
        if ((origin && strcmp(origin, expected)) ||
            (site && strcmp(site, "same-origin") && strcmp(site, "none"))) {
            respond(fd, "403 Forbidden", "<p>Cross-site request rejected.</p>", 0);
            goto out;
        }

        /* Every submission counts, including malformed ones. */
        count_try();

        if (!type || strcasecmp(type, "application/x-www-form-urlencoded")) {
            form_error(fd, "415 Unsupported Media Type", "<p>Submit the setup form.</p>");
            goto out;
        }
        if (!length || !*length) {
            form_error(fd, "411 Length Required", "<p>Request length is required.</p>");
            goto out;
        }
        for (const char *c = length; *c; c++) {
            if (!isdigit((unsigned char)*c)) {
                form_error(fd, "400 Bad Request", "<p>Invalid request length.</p>");
                goto out;
            }
        }
        if (strlen(length) > 4 || (body_len = (size_t)atoi(length)) > MAX_BODY) {
            form_error(fd, "413 Content Too Large", "<p>The submitted form is too large.</p>");
            goto out;
        }

        if (used - head_len > body_len) {
            form_error(fd, "400 Bad Request", "<p>Invalid request.</p>");
            goto out;
        }
        while (used - head_len < body_len) {
            long long left = end - now_ms();
            if (remaining() < left) left = remaining();
            if (left <= 0 || stopping) goto out;
            struct pollfd p = {fd, POLLIN, 0};
            int pr = poll(&p, 1, left > 200 ? 200 : (int)left);
            if (pr < 0 && errno != EINTR) goto out;
            if (pr <= 0) continue;
            ssize_t r = recv(fd, req + used, body_len - (used - head_len), 0);
            if (r < 0 && (errno == EINTR || errno == EAGAIN)) continue;
            if (r <= 0) goto out;
            used += (size_t)r;
        }

        char *body = req + head_len;
        char *f[4];
        if (memchr(body, 0, body_len)) {
            form_error(fd, "400 Bad Request", "<p>Invalid form.</p>");
            goto out;
        }
        body[body_len] = 0;
        if (remaining() <= 0) goto out;
        if (!decode_form(body, f)) {
            form_error(fd, "400 Bad Request", "<p>Invalid form.</p>");
            goto out;
        }

        for (char *c = f[0]; *c; c++)
            if (*c >= 'a' && *c <= 'z') *c = (char)(*c - 'a' + 'A');
        if (!constant_equal(code, f[0], CODE_LEN)) {
            syslog(LOG_WARNING, "First-boot setup rejected an incorrect code (attempt %d of %d)", tries, MAX_TRIES);
            form_error(fd, "403 Forbidden", "<p>Incorrect setup code.</p>");
            goto out;
        }

        /* A key may have been imported while this request was in progress. */
        int existing = check_existing(0);
        if (existing != 0) {
            respond(fd, "409 Conflict", "<p>Setup is no longer available.</p>", 0);
            success = 1;
            goto out;
        }

        char *k = f[1];
        for (char *c = k; *c; c++) if (*c == '\r' || *c == '\n') *c = ' ';
        while (*k == ' ') k++;
        char key[3100] = "";
        int has_key = 0;
        for (char *c = k; *c; c++) if (*c != ' ' && *c != '\t') has_key = 1;

        if (has_key && !validate_key(k, key, sizeof(key))) {
            form_error(fd, "400 Bad Request", "<p>Invalid SSH public key. Use one ed25519, RSA (2048 bits or more), or ECDSA key.</p>");
            goto out;
        }
        if (f[2][0] && !valid_password(f[2])) {
            form_error(fd, "400 Bad Request", "<p>The password must contain at least 12 characters and no more than 128 bytes, without control characters.</p>");
            goto out;
        }
        if (strcmp(f[2], f[3])) {
            form_error(fd, "400 Bad Request", "<p>The passwords do not match.</p>");
            goto out;
        }
        if (!has_key && !f[2][0]) {
            form_error(fd, "400 Bad Request", "<p>Enter an SSH public key, a password, or both.</p>");
            goto out;
        }

        /* Close the listening socket before saving and reporting success. */
        if (save_setup(key, f[2])) {
            syslog(LOG_ERR, "First-boot setup could not save credentials");
            respond(fd, "500 Internal Server Error", "<p>Setup could not be saved. Reboot the miner and try again.</p>", 0);
            tries = MAX_TRIES;
            goto out;
        }
        shutdown(listener, SHUT_RDWR);
        syslog(LOG_INFO, "First-boot setup completed");
        respond(fd, "200 OK", "<p>Setup is complete. This page is now closed.</p>", 0);
        success = 1;
    }
out:
    wipe(req, sizeof(req));
    return success;
}

/* Read the boot key file to detect changes without logging the same error repeatedly. */
int read_file(const char *name, char *buf, size_t cap, size_t *len);
static int key_file_changed(void) {
    char current[KEY_FILE_MAX];
    if (read_file("/boot/authorized_keys", current, sizeof(current), NULL)) current[0] = 0;
    int changed = strcmp(current, last_keys) != 0;
    strcpy(last_keys, current);
    return changed;
}

int main(int argc, char **argv) {
    umask(0077);
    struct rlimit no_core = {0, 0};
    setrlimit(RLIMIT_CORE, &no_core);
    prctl(PR_SET_DUMPABLE, 0);
    openlog("mujina-s9-setup", LOG_PID, LOG_AUTHPRIV);

    int port = SETUP_PORT;
    deadline = 30LL * 60 * 1000;
#ifdef SETUP_TEST
    /* Test-only overrides are not compiled into the image. */
    const char *root = getenv("MUJINA_SETUP_TEST_ROOT");
    if (!root) return 2;
    setup_root = root;
    const char *seconds = getenv("MUJINA_SETUP_TEST_MS");
    deadline = now_ms() + (seconds ? atoll(seconds) : 30000);
    port = 0;
#endif

    if (argc == 2 && !strcmp(argv[1], "--import")) {
        int rc = check_existing(1);
        return rc < 0 ? 1 : 0;
    }
    if ((argc == 2 || argc == 4) && !strcmp(argv[1], "--merge-keys")) {
        char keys[KEY_FILE_MAX];
        if (argc == 4) merged_keys(keys, sizeof(keys), argv[2], argv[3]);
        else merged_keys(keys, sizeof(keys), "/boot/authorized_keys", "/etc/dropbear/authorized_keys");
        fputs(keys, stdout);
        return 0;
    }
    if (argc != 1) return 2;

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_signal;
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    signal(SIGPIPE, SIG_IGN);

    char path[PATH_MAX];
    /* Do not disturb a setup window that is already open during this boot. */
    if (access(P(path, "/tmp/mujina-setup-started"), F_OK) == 0) {
        int configured = check_existing(0);
        return configured == 1 ? 0 : 1;
    }
    if (remove_code()) return 1;
    int existing = check_existing(1);
    if (existing) return existing < 0 ? 1 : 0;

    /* Only one setup window is allowed per boot, even if the service restarts. */
    int once = open(P(path, "/tmp/mujina-setup-started"), O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (once < 0) return 1;
    close(once);
    if (remaining() <= 0) return 0;

    static const char alphabet[] = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    unsigned char rnd[CODE_LEN];
    if (random_bytes(rnd, sizeof(rnd))) return 1;
    for (int i = 0; i < CODE_LEN; i++) code[i] = alphabet[rnd[i] & 31];
    wipe(rnd, sizeof(rnd));

    int listener = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    int yes = 1;
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_ANY);
    addr.sin_port = htons((unsigned short)port);
#ifdef SETUP_TEST
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
#endif
    if (listener < 0 || setsockopt(listener, SOL_SOCKET, SO_REUSEADDR, &yes, sizeof(yes)) ||
        bind(listener, (struct sockaddr *)&addr, sizeof(addr)) || listen(listener, 4)) {
        if (listener >= 0) close(listener);
        wipe(code, sizeof(code));
        return 1;
    }
    socklen_t alen = sizeof(addr);
    getsockname(listener, (struct sockaddr *)&addr, &alen);
    port = ntohs(addr.sin_port);

    char text[256];
    snprintf(text, sizeof(text), "Mujina S9 setup code: %s\nOpen http://<miner-ip>:8081/ within 30 minutes of boot.\n", code);
    int rc = 0;
    if (write_file("/boot/setup-code.txt", text)) {
        syslog(LOG_WARNING, "Could not write the setup code to the boot partition; showing it on the serial console only");
    }
    int console = open(P(path, "/dev/console"), O_WRONLY | O_NOCTTY | O_CLOEXEC);
    if (console >= 0) {
        char serial[512];
        int n = snprintf(serial, sizeof(serial), "\n%s", text);
        if (write(console, serial, (size_t)n) < 0) syslog(LOG_WARNING, "Could not write to the serial console");
        wipe(serial, sizeof(serial));
        close(console);
    }
    wipe(text, sizeof(text));
    syslog(LOG_INFO, "First-boot setup is open on port %d", port);

#ifdef SETUP_TEST
    char ready[32];
    snprintf(ready, sizeof(ready), "%d\n", port);
    write_file("/tmp/setup-ready", ready);
#endif

    key_file_changed();
    long long next_check = now_ms() + 1000;
    while (!stopping && tries < MAX_TRIES && remaining() > 0) {
        struct pollfd p = {listener, POLLIN, 0};
        int pr = poll(&p, 1, 200);
        if (pr > 0 && (p.revents & POLLIN)) {
            int fd = accept4(listener, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
            if (fd >= 0) {
                int done = handle(fd, port, listener);
                /* Send the response before discarding unread request bytes,
                 * so the client sees the error instead of a connection reset. */
                shutdown(fd, SHUT_WR);
                char discard[1024];
                long long drain_end = now_ms() + 100;
                for (int total = 0; total < 16384 && now_ms() < drain_end;) {
                    struct pollfd wait = {fd, POLLIN, 0};
                    if (poll(&wait, 1, 20) <= 0) break;
                    ssize_t got = recv(fd, discard, sizeof(discard), 0);
                    if (got <= 0) break;
                    total += (int)got;
                }
                wipe(discard, sizeof(discard));
                close(fd);
                if (done) break;
            }
        } else if (pr < 0 && errno != EINTR) {
            rc = 1;
            break;
        }
        if (now_ms() >= next_check) {
            next_check = now_ms() + 1000;
            if (check_existing(key_file_changed()) != 0) break;
        }
    }

    close(listener);
    wipe(code, sizeof(code));
    if (remove_code()) rc = 1;
    syslog(LOG_INFO, "First-boot setup port closed");
    closelog();
    return rc;
}
