#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Integration tests for first-boot setup. The test binary redirects all files
# into a temporary directory and listens only on the loopback interface.
import base64, ctypes, ctypes.util, os, socket, struct, subprocess, sys, tempfile, time
import unittest
from pathlib import Path
from urllib.parse import urlencode

BIN = str(Path(sys.argv.pop(1) if len(sys.argv) > 1 else "./mujina-s9-setup.test").resolve())
HERE = Path(__file__).resolve().parent
TMP = tempfile.TemporaryDirectory()
WORK = Path(TMP.name)

def field(data):
    if isinstance(data, str):
        data = data.encode()
    return struct.pack(">I", len(data)) + data

def public_key(kind, *parts, comment=""):
    blob = field(kind) + b"".join(field(p) for p in parts)
    return kind + " " + base64.b64encode(blob).decode() + comment

ED1 = public_key("ssh-ed25519", bytes(range(32)))
ED2 = public_key("ssh-ed25519", bytes(range(1, 33)))
RSA = public_key("ssh-rsa", b"\x01\x00\x01", b"\x00" + b"\xff" * 256)
RSA_SMALL = public_key("ssh-rsa", b"\x01\x00\x01", b"\x00" + b"\xff" * 128)
EC = public_key("ecdsa-sha2-nistp256", "nistp256", b"\x04" + b"\x01" * 64)

# Capture syslog calls without sending test messages to the host's log.
hook = WORK / "log.c"
hook.write_text(r"""
#define _GNU_SOURCE
#include <stdio.h>
#include <stdarg.h>
#include <stdlib.h>
void syslog(int priority, const char *fmt, ...) {
    const char *p = getenv("MUJINA_TEST_LOG");
    if (!p) return;
    FILE *f = fopen(p, "a");
    if (!f) return;
    va_list ap;
    va_start(ap, fmt);
    vfprintf(f, fmt, ap);
    va_end(ap);
    fputc('\n', f);
    fclose(f);
}
void __syslog_chk(int priority, int flag, const char *fmt, ...) {
    char buf[2048];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    syslog(priority, "%s", buf);
}
""")
subprocess.run(["cc", "-shared", "-fPIC", "-o", str(WORK / "log.so"), str(hook)], check=True)

class SetupTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=WORK)
        self.root = Path(self.temp.name)
        for d in ("boot", "etc/dropbear", "tmp", "dev"):
            (self.root / d).mkdir(parents=True, exist_ok=True)
        self.write("etc/shadow", "root:!:19000:0:99999:7:::\ndaemon:*:19000:0:99999:7:::\n")
        self.write("dev/console", "")
        self.env = dict(os.environ, MUJINA_SETUP_TEST_ROOT=str(self.root),
                        MUJINA_TEST_LOG=str(self.root / "log"), LD_PRELOAD=str(WORK / "log.so"))
        self.proc = None
        self.port = None

    def tearDown(self):
        self.stop()
        self.temp.cleanup()

    def write(self, name, data):
        p = self.root / name
        if isinstance(data, bytes):
            p.write_bytes(data)
        else:
            p.write_text(data)

    def read(self, name):
        return (self.root / name).read_text()

    def exists(self, name):
        return os.path.lexists(self.root / name)

    def cli(self, *args):
        return subprocess.run([BIN, *args], env=self.env, text=True, capture_output=True, timeout=10)

    def start(self, timeout=None):
        # Simulate a new boot: /tmp does not persist across boots.
        for name in ("tmp/mujina-setup-started", "tmp/setup-ready"):
            (self.root / name).unlink(missing_ok=True)
        env = dict(self.env)
        if timeout:
            env["MUJINA_SETUP_TEST_MS"] = str(timeout)
        self.proc = subprocess.Popen([BIN], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        end = time.time() + 5
        while time.time() < end:
            if self.exists("tmp/setup-ready"):
                self.port = int(self.read("tmp/setup-ready"))
                return True
            if self.proc.poll() is not None:
                return False
            time.sleep(.02)
        self.fail("setup service did not start or exit")

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        if self.proc:
            self.proc.communicate()
            self.proc = None

    def code(self):
        return self.read("boot/setup-code.txt").splitlines()[0].split(": ", 1)[1]

    def raw(self, data):
        with socket.create_connection(("127.0.0.1", self.port), timeout=5) as s:
            s.sendall(data)
            out = b""
            while True:
                chunk = s.recv(4096)
                if not chunk:
                    break
                out += chunk
        text = out.decode(errors="replace")
        return int(text.split()[1]), text

    def get(self, target="/", host=None):
        host = host or f"127.0.0.1:{self.port}"
        return self.raw(f"GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n".encode())

    def post_body(self, body, extra="", length=None):
        if isinstance(body, str):
            body = body.encode()
        n = len(body) if length is None else length
        head = (f"POST /setup HTTP/1.1\r\nHost: 127.0.0.1:{self.port}\r\n"
                f"Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {n}\r\n{extra}\r\n")
        return self.raw(head.encode() + body)

    def post(self, code=None, key="", password="", confirm=None):
        return self.post_body(urlencode({
            "code": self.code() if code is None else code,
            "ssh_key": key, "password": password,
            "confirm": password if confirm is None else confirm}))

    def assert_closed(self):
        self.assertEqual(self.proc.wait(timeout=6), 0)
        with self.assertRaises(OSError):
            socket.create_connection(("127.0.0.1", self.port), timeout=1).close()
        self.assertFalse(self.exists("boot/setup-code.txt"))

    def assert_open_unconfigured(self):
        self.assertEqual(self.get()[0], 200)
        self.assertFalse(self.exists("etc/mujina-setup-done"))

    def test_sd_key_skips_setup(self):
        self.write("boot/authorized_keys", "\ufeff# owner\r\n" + ED1 + " my computer\r\n\r\n" + EC)
        self.write("boot/setup-code.txt", "stale code\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(self.read("etc/dropbear/authorized_keys"), ED1 + "\n" + EC + "\n")
        self.assertEqual(os.stat(self.root / "etc/dropbear/authorized_keys").st_mode & 0o777, 0o600)
        self.assertTrue(self.exists("etc/mujina-setup-done"))
        self.assertFalse(self.exists("boot/setup-code.txt"))
        self.assertFalse(self.start())
        self.assertEqual(self.proc.returncode, 0)
        self.assertEqual(self.read("dev/console"), "")

    def test_sd_key_direct_start(self):
        self.write("boot/authorized_keys", RSA + "\n")
        self.assertFalse(self.start())
        self.assertEqual(self.read("etc/dropbear/authorized_keys"), RSA + "\n")
        self.assertTrue(self.exists("etc/mujina-setup-done"))

    def test_sd_key_closes_open_page(self):
        self.assertTrue(self.start())
        self.assert_open_unconfigured()
        self.write("boot/authorized_keys", "not a key\n")
        time.sleep(1.3)
        self.assert_open_unconfigured()
        self.write("boot/authorized_keys", ED1 + "\n")
        self.assert_closed()
        self.assertEqual(self.read("etc/dropbear/authorized_keys"), ED1 + "\n")
        self.assertTrue(self.exists("etc/mujina-setup-done"))

    def test_no_key_opens_page(self):
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertTrue(self.start())
        code = self.code()
        self.assertEqual(len(code), 12)
        self.assertTrue(set(code) <= set("ABCDEFGHJKLMNPQRSTUVWXYZ23456789"))
        self.assertIn(code, self.read("dev/console"))
        status, page = self.get()
        self.assertEqual(status, 200)
        self.assertNotIn(code, page)
        for header in ("Content-Security-Policy: default-src 'none'; form-action 'self'",
                       "X-Content-Type-Options: nosniff", "X-Frame-Options: DENY",
                       "Cache-Control: no-store", "Referrer-Policy:", "Permissions-Policy:",
                       "Cross-Origin-Opener-Policy: same-origin"):
            self.assertIn(header, page)
        for target in ("/api", "/../etc/shadow", "/setup-code.txt"):
            self.assertEqual(self.get(target)[0], 404)
        self.assertEqual(self.get(host=f"attacker.example:{self.port}")[0], 403)
        # Starting the service again during the same boot must not reopen it.
        self.assertNotEqual(self.cli().returncode, 0)

    def test_invalid_sd_keys_open_page(self):
        invalid = [
            "ssh-ed25519 INVALID-SECRET-LOOKING-DATA",
            RSA_SMALL,
            'command="sh" ' + ED1,
            public_key("ssh-dss", b"1234"),
            "$(touch " + str(self.root / "injected") + ")",
        ]
        self.write("boot/authorized_keys", "\n".join(invalid) + "\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertFalse(self.exists("etc/dropbear/authorized_keys"))
        self.assertTrue(self.start())
        self.assert_open_unconfigured()
        log = self.read("log")
        self.assertIn("line 1", log)
        for key in invalid:
            self.assertNotIn(key, log)
        self.assertNotIn("INVALID-SECRET", log)
        self.assertFalse(self.exists("injected"))

    def test_oversized_and_symlink_sd_files(self):
        for data in (b"A" * 20000, ED1.encode() + b"\x00\n"):
            self.write("boot/authorized_keys", data)
            self.assertEqual(self.cli("--import").returncode, 0)
            self.assertFalse(self.exists("etc/mujina-setup-done"))
        (self.root / "boot/authorized_keys").unlink()
        self.write("other", ED1 + "\n")
        os.symlink(self.root / "other", self.root / "boot/authorized_keys")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertTrue(self.start())
        self.assert_open_unconfigured()

    def test_mixed_sd_keys(self):
        self.write("boot/authorized_keys", "bad key\n" + ED2 + "\n")
        self.assertFalse(self.start())
        self.assertEqual(self.read("etc/dropbear/authorized_keys"), ED2 + "\n")

    def test_web_key_setup(self):
        self.assertTrue(self.start())
        self.assertEqual(self.post(key=ED1 + " owner\r\n")[0], 200)
        self.assert_closed()
        self.assertEqual(self.read("etc/dropbear/authorized_keys"), ED1 + "\n")
        self.assertEqual(self.read("boot/authorized_keys"), ED1 + "\n")
        self.assertTrue(self.exists("etc/mujina-setup-done"))
        self.assertTrue(self.read("etc/shadow").startswith("root:!:"))
        self.stop()
        self.assertFalse(self.start())

    def test_web_password_setup(self):
        password = "local console password $;&"
        self.assertTrue(self.start())
        code = self.code()
        self.assertEqual(self.post(password="short")[0], 400)
        self.assertEqual(self.post(password=password, confirm="different password")[0], 400)
        self.assertEqual(self.post(code=code.lower(), password=password)[0], 200)
        self.assert_closed()
        shadow = self.read("etc/shadow")
        hashed = shadow.splitlines()[0].split(":")[1]
        self.assertTrue(hashed.startswith("$6$"))
        libc = ctypes.CDLL(ctypes.util.find_library("crypt") or "libcrypt.so.1")
        libc.crypt.restype = ctypes.c_char_p
        self.assertEqual(libc.crypt(password.encode(), hashed.encode()).decode(), hashed)
        self.assertIn("daemon:*:19000", shadow)
        self.assertNotIn(password, shadow)
        self.assertNotIn(password, self.read("log"))
        self.assertNotIn(code, self.read("log"))
        self.assertFalse(self.exists("etc/dropbear/authorized_keys"))
        self.stop()
        self.assertFalse(self.start())

    def test_supported_web_keys(self):
        for key in (RSA, EC, public_key("ecdsa-sha2-nistp384", "nistp384", b"\x04" + b"\x01" * 96),
                    public_key("ecdsa-sha2-nistp521", "nistp521", b"\x04" + b"\x01" * 132)):
            with self.subTest(kind=key.split()[0]):
                self.stop()
                for name in ("boot/authorized_keys", "etc/dropbear/authorized_keys", "etc/mujina-setup-done"):
                    (self.root / name).unlink(missing_ok=True)
                self.assertTrue(self.start())
                self.assertEqual(self.post(key=key)[0], 200)
                self.assert_closed()

    def test_generated_openssh_key(self):
        path = self.root / "generated"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(path)], check=True)
        self.write("boot/authorized_keys", (self.root / "generated.pub").read_text())
        self.assertFalse(self.start())
        self.assertEqual(self.read("etc/dropbear/authorized_keys").split(),
                         (self.root / "generated.pub").read_text().split()[:2])

    def test_invalid_web_keys(self):
        self.assertTrue(self.start())
        for key in (RSA_SMALL, 'command="sh" ' + ED1, "", "ssh-ed25519 AAAA"):
            self.assertEqual(self.post(key=key)[0], 400)
        self.assertFalse(self.exists("etc/mujina-setup-done"))
        self.assertFalse(self.exists("etc/dropbear/authorized_keys"))

    def test_lockout_and_new_code(self):
        self.assertTrue(self.start())
        old = self.code()
        for supplied in ("", "AAAAAAAAAAAA", old + "A", "AAAAAAAAAAAAA"):
            self.assertEqual(self.post(code=supplied, key=ED1)[0], 403)
        self.assertEqual(self.post(code="WRONG", key=ED1)[0], 403)
        self.assert_closed()
        self.assertFalse(self.exists("etc/mujina-setup-done"))
        self.assertFalse(self.exists("etc/dropbear/authorized_keys"))
        self.stop()
        self.assertTrue(self.start())
        self.assertNotEqual(self.code(), old)
        self.assertEqual(self.post(code=old, key=ED1)[0], 403)
        self.assertEqual(self.post(key=ED1)[0], 200)
        self.assert_closed()

    def test_injection_and_oversized_requests(self):
        marker = self.root / "injected"
        self.assertTrue(self.start())
        injection = "; touch " + str(marker)
        self.assertEqual(self.post(code=injection, key=ED1)[0], 403)
        self.assertEqual(self.post(key="$(touch " + str(marker) + ")")[0], 400)
        self.assertEqual(self.post_body("", length=9000)[0], 413)
        self.assertEqual(self.post_body("code=%00&ssh_key=&password=&confirm=")[0], 400)
        c = self.code()
        self.assertEqual(self.post_body(urlencode({"code": c, "ssh_key": ED1, "password": "", "confirm": ""})
                                        + "&code=" + c)[0], 400)
        self.assert_closed()
        self.assertFalse(marker.exists())
        self.assertFalse(self.exists("etc/mujina-setup-done"))

    def test_cross_site_and_large_headers(self):
        self.assertTrue(self.start())
        body = urlencode({"code": self.code(), "ssh_key": ED1, "password": "", "confirm": ""})
        self.assertEqual(self.post_body(body, "Origin: http://attacker.example\r\n")[0], 403)
        self.assertEqual(self.raw(b"GET / HTTP/1.1\r\nX-Fill: " + b"a" * 4096 + b"\r\n\r\n")[0], 431)
        self.assertEqual(self.post_body(body, "Transfer-Encoding: chunked\r\n")[0], 400)
        self.assert_open_unconfigured()
        self.assertEqual(self.post_body(body, f"Origin: http://127.0.0.1:{self.port}\r\n")[0], 200)
        self.assert_closed()

    def test_timeout(self):
        self.assertTrue(self.start(timeout=500))
        self.assert_closed()
        self.assertFalse(self.exists("etc/mujina-setup-done"))
        self.stop()
        self.assertTrue(self.start())

    def test_marker_keeps_setup_closed(self):
        self.write("etc/mujina-setup-done", "done\n")
        self.write("boot/setup-code.txt", "stale\n")
        self.assertFalse(self.start())
        self.assertFalse(self.exists("boot/setup-code.txt"))

    def test_nand_key_merge(self):
        self.write("boot/authorized_keys", ED1 + " sd\ninvalid\n" + ED2 + "\n")
        self.write("etc/dropbear/authorized_keys", ED2 + "\n" + EC + "\n")
        result = self.cli("--merge-keys")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, ED1 + "\n" + ED2 + "\n" + EC + "\n")

    def test_first_boot_defaults_preserve_transferred_password(self):
        # Run only the password section, redirected to the temporary filesystem.
        script = (HERE.parent / "image/rootfs/etc/uci-defaults/99-mujina-s9").read_text()
        start = script.index("if [ ! -f /etc/mujina-setup-done ]")
        section = script[start:script.index("\nfi", start) + 3]
        section = section.replace("/etc/", str(self.root / "etc") + "/")
        self.write("etc/shadow", "root:$6$salt$hash:19000::::::\n")
        self.write("etc/mujina-setup-done", "done\n")
        subprocess.run(["sh", "-eu", "-c", section], check=True)
        self.assertEqual(self.read("etc/shadow"), "root:$6$salt$hash:19000::::::\n")
        (self.root / "etc/mujina-setup-done").unlink()
        subprocess.run(["sh", "-eu", "-c", section], check=True)
        self.assertEqual(self.read("etc/shadow"), "root:!:19000::::::\n")

if __name__ == "__main__":
    unittest.main(verbosity=2)
