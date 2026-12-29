#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
# Tests for SSH key import and login settings. All files are redirected to a temporary directory.
import base64, ctypes, ctypes.util, os, struct, subprocess, sys, tempfile
import unittest
from pathlib import Path

BIN = str(Path(sys.argv.pop(1) if len(sys.argv) > 1 else "./mujina-s9-keys.test").resolve())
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
# AddressSanitizer's runtime must be first in the loaded library list.
PRELOAD = str(WORK / "log.so")
for line in subprocess.run(["ldd", BIN], text=True, capture_output=True).stdout.splitlines():
    parts = line.split()
    if len(parts) >= 3 and parts[0].startswith("libasan.so") and parts[1] == "=>":
        PRELOAD = parts[2] + ":" + PRELOAD

REPO = HERE.parents[2]
FS = HERE.parent / "image/rootfs"
import runpy
DOCS = runpy.run_path(str(HERE.parent / "image/check-security-docs.py"))
WARNING = DOCS["MOTD"]

class LoginTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=WORK)
        self.base = Path(self.temp.name)
        for d in ("boot", "etc/dropbear", "tmp"):
            (self.base / d).mkdir(parents=True, exist_ok=True)
        self.default = (FS / "etc/mujina-default-root-hash").read_text().strip()
        (self.base / "etc/mujina-default-root-hash").write_text(self.default + "\n")
        self.set_hash(self.default)
        (self.base / "usr/bin").mkdir(parents=True)
        (self.base / "usr/bin/mujina-s9-keys").symlink_to(BIN)
        self.env = dict(os.environ, MUJINA_KEYS_TEST_ROOT=str(self.base),
                        MUJINA_LOGIN_TEST_ROOT=str(self.base),
                        MUJINA_TEST_LOG=str(self.base / "log"), LD_PRELOAD=PRELOAD)

    def tearDown(self):
        self.temp.cleanup()

    def set_hash(self, h):
        (self.base / "etc/shadow").write_text(f"root:{h}:19000:0:99999:7:::\ndaemon:*:19000::::::\n")

    def cli(self, *args):
        return subprocess.run([BIN, *args], env=self.env, text=True, capture_output=True, timeout=10)

    def warning(self):
        return subprocess.run(["sh", str(FS / "usr/libexec/mujina-login-warning")],
                              env=self.env, text=True, capture_output=True, check=True).stdout

    def installed(self):
        p = self.base / "etc/dropbear/authorized_keys"
        return p.read_text() if p.exists() else ""

    def defaults(self):
        # Run the password portion of first-boot initialization against temporary files.
        script = (FS / "etc/uci-defaults/99-mujina-s9").read_text()
        a = script.index("current_hash=")
        b = script.index("/etc/init.d/mujina-bootlog enable")
        part = script[a:b].replace("/etc/", str(self.base / "etc") + "/")
        subprocess.run(["sh", "-eu", "-c", part], check=True)

    def test_default_password_hash(self):
        self.assertTrue(self.default.startswith("$6$"))
        lib = ctypes.CDLL(ctypes.util.find_library("crypt"))
        lib.crypt.restype = ctypes.c_char_p
        lib.crypt.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
        self.assertEqual(lib.crypt(b"root", self.default.encode()).decode(), self.default)
        self.assertNotEqual(lib.crypt(b"wrong", self.default.encode()).decode(), self.default)

    def test_first_boot_preserves_passwords(self):
        for h in (self.default, "$6$changedsalt$changedhash", "!"):
            self.set_hash(h)
            self.defaults()
            self.assertEqual((self.base / "etc/shadow").read_text().split(":")[1], h)
        self.set_hash("")
        self.defaults()
        self.assertEqual((self.base / "etc/shadow").read_text().split(":")[1], self.default)
        self.assertEqual((self.base / "etc/shadow").stat().st_mode & 0o777, 0o600)
        self.assertIn("daemon:*:", (self.base / "etc/shadow").read_text())
        (self.base / "etc/shadow").unlink()
        self.defaults()
        self.assertEqual((self.base / "etc/shadow").read_text().split(":")[1], self.default)
        (self.base / "etc/shadow").write_text("daemon:*:19000::::::\n")
        self.defaults()
        shadow = (self.base / "etc/shadow").read_text()
        self.assertIn("daemon:*:", shadow)
        self.assertIn("root:" + self.default + ":", shadow)

    def test_warning_default_and_changed(self):
        self.assertEqual(self.warning(), WARNING + "\n")
        expected = DOCS["TEMPLATE"].replace(
            "[section]", 'the /boot/README.txt section "Make the web UI local-only"')
        self.assertEqual(self.warning(), expected + "\n")
        self.assertEqual(DOCS["check_motd"](self.warning(), FS.parent / "boot/README.txt"), [])
        for h in ("$6$changedsalt$changedhash", "!", ""):
            self.set_hash(h)
            self.assertEqual(self.cli("--check-default-password").returncode, 1)
            self.assertEqual(self.warning(), WARNING + "\n")

    def test_warning_checks_password_with_different_salts(self):
        lib = ctypes.CDLL(ctypes.util.find_library("crypt"))
        lib.crypt.restype = ctypes.c_char_p
        lib.crypt.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
        for salt in ("$1$othersalt$", "$5$othersalt$", "$6$othersalt$",
                     "$2b$04$abcdefghijklmnopqrstuu"):
            with self.subTest(algorithm=salt):
                default = lib.crypt(b"root", salt.encode()).decode()
                changed = lib.crypt(b"different", salt.encode()).decode()
                self.assertNotEqual(default, self.default)
                self.set_hash(default)
                self.assertEqual(self.cli("--check-default-password").returncode, 0)
                self.assertEqual(self.warning(), WARNING + "\n")
                self.set_hash(changed)
                self.assertEqual(self.cli("--check-default-password").returncode, 1)
                self.assertEqual(self.warning(), WARNING + "\n")
        # The password check uses /etc/shadow, not the saved initial hash.
        (self.base / "etc/mujina-default-root-hash").unlink()
        self.set_hash(self.default)
        self.assertEqual(self.cli("--check-default-password").returncode, 0)
        self.set_hash("!" + self.default)
        self.assertEqual(self.cli("--check-default-password").returncode, 1)

    def test_warning_reports_password_check_errors(self):
        shadow = self.base / "etc/shadow"
        error = WARNING + "\nWARNING: could not verify default password; assume the root password is the default.\n"
        cases = [b"", b"daemon:*:19000::::::\n", b"root:missing-separator\n",
                 b"root:$unknown$abc:19000::::::\n", b"root:\x00:19000::::::\n",
                 b"x" * 16384]
        for data in cases:
            with self.subTest(data=data[:30]):
                shadow.write_bytes(data)
                self.assertEqual(self.cli("--check-default-password").returncode, 2)
                self.assertEqual(self.warning(), error)
        shadow.unlink()
        self.assertEqual(self.cli("--check-default-password").returncode, 2)
        self.assertEqual(self.warning(), error)
        # A missing checker must also warn without preventing login.
        (self.base / "usr/bin/mujina-s9-keys").unlink()
        result = subprocess.run(["sh", str(FS / "usr/libexec/mujina-login-warning")],
                                env=self.env, text=True, capture_output=True)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, error)

    def test_login_profile_includes_warning_in_all_modes(self):
        profile = (FS / "etc/profile").read_text()
        line = "[ -x /usr/libexec/mujina-login-warning ] && /usr/libexec/mujina-login-warning"
        self.assertIn(line, profile)
        # The call follows the normal-boot-only profile.d block, so failsafe sees it too.
        self.assertGreater(profile.index(line), profile.index("unset FILE SNIPPET"))
        snippet = line.replace("/usr/libexec/mujina-login-warning", str(FS / "usr/libexec/mujina-login-warning"))
        for failsafe in ("", "1"):
            env = dict(self.env, FAILSAFE=failsafe)
            out = subprocess.run(["sh", "-c", snippet], env=env, text=True, capture_output=True, check=True)
            self.assertEqual(out.stdout, WARNING + "\n")

    def test_exact_warning_in_documentation(self):
        expected = 'SECURITY WARNING: By default this image accepts logins as root with the password "root" on the console and over SSH, and its web UI and API listen on your whole local network (port 80) with no login. Anyone who can reach this miner on your network can take full control of it, change its pool and payout settings, and change voltage, frequency and fan settings, which can damage the hardware. Use it only on a network you trust, never expose it to the internet, change the root password right away with `passwd`, and see [section] to make the web UI and API local-only. Provided under GPL-3.0-or-later with NO WARRANTY.'
        self.assertEqual(DOCS["TEMPLATE"], expected)
        for name in DOCS["RECIPE_DOCS"] + ["BUILD.md", "contrib/antminer-s9/image/boot/README.txt"]:
            with self.subTest(name=name):
                path = REPO / name
                text = path.read_text()
                self.assertEqual(DOCS["check_text"](path), [])
                if name.endswith(".txt"):
                    wanted = expected.replace("[section]", 'the section "Make the web UI local-only"')
                else:
                    wanted = expected.replace("[section]", "[Make the web UI local-only](#make-the-web-ui-local-only)")
                    self.assertIn("\n### Make the web UI local-only\n", text)
                self.assertIn(wanted, text)
        notes = (REPO / "RELEASE-NOTES.md").read_text()
        self.assertIn("15. Disclaimer of Warranty.", notes)
        self.assertIn("16. Limitation of Liability.", notes)
        for name in ("README.md", "RELEASE-NOTES.md"):
            self.assertIn("The web UI/API has no login yet; one is planned for a future release.",
                          (REPO / name).read_text())

        # A changed warning or a missing referenced heading must fail.
        copy = self.base / "README.md"
        original = (REPO / "README.md").read_text()
        for altered in (original.replace("can damage the hardware", "may affect the hardware"),
                        original.replace("### Make the web UI local-only", "### Other section")):
            copy.write_text(altered)
            self.assertTrue(DOCS["check_text"](copy))

    def test_dropbear_password_and_key_settings(self):
        config = (FS / "etc/config/dropbear").read_text()
        defaults = (FS / "etc/uci-defaults/99-mujina-s9").read_text()
        self.assertIn("option PasswordAuth 'on'", config)
        self.assertIn("option RootPasswordAuth 'on'", config)
        self.assertIn("dropbear.@dropbear[0].PasswordAuth='on'", defaults)
        self.assertIn("dropbear.@dropbear[0].RootPasswordAuth='on'", defaults)
        init = (FS / "etc/init.d/dropbear").read_text()
        a = init.index('procd_set_param command "$PROG"')
        b = init.index('if [ -n "$@@{iface}" ]'.replace("$@@", "$"), a)
        snippet = init[a:b]
        for passwords, rootpass, expected in (("1", "1", []), ("0", "0", ["-s", "-g"]),
                                               ("1", "0", ["-g"])):
            script = ('procd_set_param() { printf "%s\\n" "$@"; }\n'
                      'procd_append_param() { printf "%s\\n" "$@"; }\n'
                      f'PROG=dropbear; pid_file=pid; PasswordAuth={passwords}; RootPasswordAuth={rootpass}\n'
                      + snippet)
            out = subprocess.run(["sh", "-c", script], text=True, capture_output=True, check=True).stdout.splitlines()
            self.assertEqual([x for x in out if x in ("-s", "-g")], expected)
            self.assertNotIn("-B", out)
            self.assertNotIn("-w", out)

    def failsafe(self, ready, auth="on"):
        # Load the failsafe functions with mocked services and record their actions.
        script = "boot_hook_add() { :; }\n"
        script += (FS / "lib/preinit/99_10_failsafe_dropbear").read_text()
        script = script.replace("/tmp/dropbear_failsafe_", str(self.base) + "/hostkey_")
        script += "\n" + (FS / "lib/preinit/99_10_failsafe_login").read_text()
        script = script.replace("/usr/libexec/login.sh", "mock_login")
        script = script.replace("</dev/console >/dev/console 2>&1", "")
        script = script.replace("/tmp/.failsafe", str(self.base / "failsafe"))
        script += r"""
db_key_ensure() { printf key > "$1"; }
dropbear() { echo "dropbear $*" >&3; }
mock_login() { echo login; exit 0; }
failsafe_dropbear || true
failsafe_shell || true
"""
        bindir = self.base / "bin"
        bindir.mkdir(exist_ok=True)
        uci = bindir / "uci"
        uci.write_text("#!/bin/sh\necho " + auth + "\n")
        uci.chmod(0o755)
        env = dict(self.env, MUJINA_FAILSAFE_READY=str(ready),
                   PATH=str(bindir) + ":" + os.environ["PATH"])
        return subprocess.run(["sh", "-c", "exec 3>&1\n" + script], env=env, text=True, capture_output=True, timeout=10).stdout

    def test_failsafe_requires_login(self):
        normal = self.failsafe(1)
        self.assertIn("login", normal.splitlines())
        db = [l for l in normal.splitlines() if l.startswith("dropbear ")][0].split()
        self.assertNotIn("-s", db)
        self.assertNotIn("-g", db)
        self.assertNotIn("-B", db)
        disabled = self.failsafe(1, "off")
        db = [l for l in disabled.splitlines() if l.startswith("dropbear ")][0].split()
        self.assertIn("-s", db)
        self.assertIn("-g", db)
        unavailable = self.failsafe(0)
        self.assertNotIn("dropbear ", unavailable)
        self.assertNotIn("login", unavailable.splitlines())

    def test_sd_key_import(self):
        data = "\ufeff# owner\r\n" + ED1 + " my computer\r\n\r\n" + RSA + "\n" + EC
        (self.base / "boot/authorized_keys").write_text(data)
        before = (self.base / "etc/shadow").read_text()
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(self.installed(), ED1 + "\n" + RSA + "\n" + EC + "\n")
        self.assertEqual((self.base / "etc/dropbear/authorized_keys").stat().st_mode & 0o777, 0o600)
        self.assertEqual((self.base / "etc/shadow").read_text(), before)
        self.assertEqual(self.warning(), WARNING + "\n")
        # A later SD file adds its valid keys and keeps previously imported keys.
        (self.base / "boot/authorized_keys").write_text(ED2 + "\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(self.installed(), ED1 + "\n" + RSA + "\n" + EC + "\n" + ED2 + "\n")

    def test_every_boot_merges_and_preserves_installed_keys(self):
        installed = self.base / "etc/dropbear/authorized_keys"
        sd = self.base / "boot/authorized_keys"
        existing = "# added over SSH\n" + ED2 + " laptop"
        installed.write_bytes(existing.encode())
        sd.write_text(ED1 + " first\ninvalid\n" + ED1 + " duplicate\n" + ED2 + " other comment\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        expected = existing + "\n" + ED1 + "\n"
        self.assertEqual(installed.read_bytes(), expected.encode())
        inode = installed.stat().st_ino
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(installed.read_bytes(), expected.encode())
        self.assertEqual(installed.stat().st_ino, inode)

        # A key added over SSH survives another boot, even with the original SD file.
        installed.write_text(expected + EC + "\n")
        sd.write_text(RSA + "\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(installed.read_text(), expected + EC + "\n" + RSA + "\n")
        sd.unlink()
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(installed.read_text(), expected + EC + "\n" + RSA + "\n")

        # Removing a key requires editing the installed file on the miner.
        installed.write_text(EC + "\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(installed.read_text(), EC + "\n")
        boot = (FS / "etc/init.d/mujina-bootlog").read_text()
        section = boot[boot.index("\nboot() {"):boot.index("\nstart() {")]
        self.assertIn("setup_keys", section)
        self.assertIn("/usr/bin/mujina-s9-keys --import", boot)

    def test_restricted_installed_key_stays_restricted(self):
        existing = 'from="192.0.2.1" ' + ED1 + " restricted\n"
        installed = self.base / "etc/dropbear/authorized_keys"
        installed.write_text(existing)
        (self.base / "boot/authorized_keys").write_text(ED1 + "\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(installed.read_text(), existing)

    def test_large_merged_key_files(self):
        first = [public_key("ssh-ed25519", i.to_bytes(32, "big")) for i in range(200)]
        second = [public_key("ssh-ed25519", i.to_bytes(32, "big")) for i in range(200, 400)]
        sd = self.base / "boot/authorized_keys"
        sd.write_text("\n".join(first) + "\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        sd.write_text("\n".join(second) + "\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        expected = "\n".join(first + second) + "\n"
        self.assertGreater(len(expected), 16384)
        self.assertEqual(self.installed(), expected)
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(self.installed(), expected)
        result = self.cli("--merge-keys")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, expected)

        installed = self.base / "etc/dropbear/authorized_keys"
        full = "#" + "a" * (128 * 1024 - 20) + "\n"
        installed.write_text(full)
        sd.write_text(ED1 + "\n")
        self.assertEqual(self.cli("--import").returncode, 1)
        self.assertEqual(installed.read_text(), full)
        result = self.cli("--merge-keys")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")

    def test_unreadable_installed_keys_are_not_overwritten(self):
        installed = self.base / "etc/dropbear/authorized_keys"
        (self.base / "boot/authorized_keys").write_text(ED1 + "\n")
        installed.write_bytes(ED2.encode() + b"\x00\n")
        self.assertEqual(self.cli("--import").returncode, 1)
        self.assertEqual(installed.read_bytes(), ED2.encode() + b"\x00\n")
        installed.unlink()
        other = self.base / "other"
        other.write_text(ED2 + "\n")
        installed.symlink_to(other)
        self.assertEqual(self.cli("--import").returncode, 1)
        self.assertTrue(installed.is_symlink())
        self.assertEqual(other.read_text(), ED2 + "\n")

    def test_generated_openssh_key(self):
        path = self.base / "generated"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(path)], check=True)
        key = (self.base / "generated.pub").read_text()
        (self.base / "boot/authorized_keys").write_text(key)
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(self.installed().split(), key.split()[:2])

    def test_missing_and_invalid_sd_keys(self):
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(self.installed(), "")
        invalid = ["ssh-ed25519 INVALID-LOOKING-DATA", RSA_SMALL, 'command="sh" ' + ED1,
                   public_key("ssh-dss", b"1234"), "$(touch " + str(self.base / "injected") + ")"]
        (self.base / "boot/authorized_keys").write_text("\n".join(invalid) + "\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(self.installed(), "")
        log = (self.base / "log").read_text()
        for i, key in enumerate(invalid, 1):
            self.assertIn(f"line {i}", log)
            self.assertNotIn(key, log)
        self.assertFalse((self.base / "injected").exists())
        (self.base / "etc/dropbear/authorized_keys").write_text(ED2 + "\n")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(self.installed(), ED2 + "\n")

    def test_oversized_and_symlink_sd_files(self):
        for data in (b"A" * 20000, ED1.encode() + b"\x00\n"):
            (self.base / "boot/authorized_keys").write_bytes(data)
            self.assertEqual(self.cli("--import").returncode, 0)
            self.assertEqual(self.installed(), "")
        (self.base / "boot/authorized_keys").unlink()
        (self.base / "other").write_text(ED1 + "\n")
        os.symlink(self.base / "other", self.base / "boot/authorized_keys")
        self.assertEqual(self.cli("--import").returncode, 0)
        self.assertEqual(self.installed(), "")

    def test_merge_and_no_server(self):
        (self.base / "boot/authorized_keys").write_text(ED1 + "\ninvalid\n")
        (self.base / "etc/dropbear/authorized_keys").write_text(ED1 + "\n" + ED2 + "\n")
        result = self.cli("--merge-keys")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, ED1 + "\n" + ED2 + "\n")
        self.assertEqual(self.cli().returncode, 2)
        self.assertFalse((FS / "etc/init.d/mujina-setup").exists())
        self.assertFalse((HERE.parent / "setup").exists())

    def test_merge_documented(self):
        for name in ("README.md", "BUILD.md", "RELEASE-NOTES.md",
                     "contrib/antminer-s9/image/README.md",
                     "contrib/antminer-s9/image/boot/README.txt", "docs/antminer-s9.md"):
            with self.subTest(name=name):
                text = " ".join((REPO / name).read_text().replace(">", " ").split())
                self.assertIn("/etc/dropbear/authorized_keys", text)
                self.assertRegex(text.lower(), r"every boot")

if __name__ == "__main__":
    unittest.main(verbosity=2)
