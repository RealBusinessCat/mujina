#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# Offline tests for the image's web listener and internet-exposure check.
import re, runpy, subprocess, tempfile, unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
EXPOSURE = runpy.run_path(str(HERE / "check-exposure.py"))

class ImageSecurityTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name) / "root"
        self.put("lib/apk/db/installed", "P:dropbear\n\nP:busybox\n")
        self.put("etc/init.d/dropbear", "#!/bin/sh\n/usr/sbin/dropbear -F\n")

    def tearDown(self):
        self.temp.cleanup()

    def put(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def test_clean_image_and_incoming_ssh(self):
        self.put("etc/rc.local", "#!/bin/sh\nssh -N -L 8080:127.0.0.1:80 server.example.com\n")
        self.assertEqual(EXPOSURE["check"](self.root), [])

    def test_rejects_packages_binaries_and_services(self):
        names = ["miniupnpd", "upnpc", "natpmpc", "autossh", "frpc", "frps",
                 "tailscale", "zerotier", "ngrok", "wg", "wireguard", "cloudflared"]
        for name in names:
            for location in ("package", f"usr/bin/{name}", f"etc/init.d/{name}",
                             f"etc/rc.d/S99{name}"):
                with self.subTest(name=name, location=location):
                    if location == "package":
                        p = self.put("lib/apk/db/installed", f"P:{name}\n")
                    else:
                        p = self.put(location, "test\n")
                    result = subprocess.run(["python3", str(HERE / "check-exposure.py"), str(self.root)],
                                            text=True, capture_output=True)
                    self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                    p.unlink()
                    self.put("lib/apk/db/installed", "P:dropbear\n")

    def test_rejects_renamed_links_and_startup_commands(self):
        link = self.root / "etc/rc.d/S99custom"
        link.parent.mkdir(parents=True)
        link.symlink_to("../init.d/tailscale")
        self.assertTrue(EXPOSURE["check"](self.root))
        link.unlink()
        self.assertTrue(EXPOSURE["check"](self.root, [("bin/ngrok", None)]))
        for command in ("ssh -N -R 8080:127.0.0.1:80 server.example.com",
                        "dbclient -NR 22:localhost:22 server.example.com",
                        "RemoteForward 8080 localhost:80",
                        "option proto 'wireguard'"):
            with self.subTest(command=command):
                p = self.put("etc/rc.local", "#!/bin/sh\n" + command + "\n")
                self.assertTrue(EXPOSURE["check"](self.root))
                p.unlink()

    def test_missing_package_database_fails(self):
        (self.root / "lib/apk/db/installed").unlink()
        self.assertTrue(EXPOSURE["check"](self.root))

    def run_init(self, settings):
        # Redirect all device paths and replace service management with stubs.
        self.put("bin/guard", "#!/bin/sh\nexit 0\n").chmod(0o755)
        self.put("lib/functions/mujina.sh", "mujina_mount_boot() { return 0; }\n")
        self.put("sys/class/uio/uio0/name", "fan-control\n")
        for chain in (6, 7, 8):
            self.put(f"sys/class/uio/uio{chain}/name", f"chain{chain}-common\n")
        env = self.put("boot/mujina.env", settings)
        script = (HERE / "rootfs/etc/init.d/mujina-minerd").read_text()
        replacements = {
            ". /lib/functions/mujina.sh": f'. "{self.root}/lib/functions/mujina.sh"',
            "PROG=/usr/bin/mujina-s9-guard": f'PROG="{self.root}/bin/guard"',
            "ENVFILE=/boot/mujina.env": f'ENVFILE="{env}"',
            "MLOG=/boot/mujina.log": f'MLOG="{self.root}/boot/mujina.log"',
            "/sys/class/uio/": f"{self.root}/sys/class/uio/",
            "/tmp/mujina.env.XXXXXX": f"{self.root}/mujina.env.XXXXXX",
        }
        for old, new in replacements.items():
            self.assertIn(old, script)
            script = script.replace(old, new)
        init = self.put("init", script)
        stubs = r'''
logger() { :; }
sync() { :; }
procd_open_instance() { :; }
procd_close_instance() { :; }
procd_set_param() {
 if [ "$1" = env ]; then
   for value in "$@"; do
     case "$value" in MUJINA_API_LISTEN=*) printf '%s\n' "$value" ;; esac
   done
 fi
}
. "$1"
FPGA_STATUS() { echo ok; }
start_service
'''
        # Stub the board check; no hardware is used.
        name = 'mujina_fpga_status'
        stubs = stubs.replace("FPGA_STATUS", name)
        result = subprocess.run(["sh", "-c", stubs, "test", str(init)],
                                text=True, capture_output=True, check=True)
        return result.stdout.splitlines()

    def test_image_listener_default_and_overrides(self):
        generic = (HERE / "boot/mujina.env").read_text()
        self.assertEqual(self.run_init(generic), ["MUJINA_API_LISTEN=0.0.0.0:80"])
        self.assertEqual(self.run_init(""), ["MUJINA_API_LISTEN=0.0.0.0:80"])
        for address in ("127.0.0.1:80", "0.0.0.0:80"):
            with self.subTest(address=address):
                self.assertEqual(self.run_init(generic + f"\nMUJINA_API_LISTEN={address}\r\n"),
                                 [f"MUJINA_API_LISTEN={address}"])

    def test_invalid_listener_settings_fall_back_to_local_only(self):
        invalid = [
            "MUJINA_API_LISTEN=",
            'MUJINA_API_LISTEN=""',
            "MUJINA_API_LISTEN=127.0.0..1:80",
            "MUJINA_API_LISTEN=256.0.0.1:80",
            "MUJINA_API_LISTEN=0.0.0.0:0",
            "MUJINA_API_LISTEN=0.0.0.0:65536",
            "MUJINA_API_LISTEN=0.0.0.0:http",
            "MUJINA_API_LISTEN=http://0.0.0.0:80",
            "MUJINA_API_LISTEN=[:::1]:80",
            "MUJINA_API_LISTEN=[::1]",
            "MUJINA_API_LISTEN=127.0.0.1;reboot",
            "MUJINA_API_LISTN=127.0.0.1:80",
            "mujina_api_listen=127.0.0.1:80",
            "MUJINA_API_LISTEN 127.0.0.1:80",
            "MUJINA_API_LISTEN:127.0.0.1:80",
            "export MUJINA_API_LISTEN=127.0.0.1:80",
            "MUJINA_API_LISTEN =127.0.0.1:80",
        ]
        log = self.root / "boot/mujina.log"
        for entry in invalid:
            with self.subTest(entry=entry):
                log.unlink(missing_ok=True)
                self.assertEqual(self.run_init(entry + "\n"), ["MUJINA_API_LISTEN=127.0.0.1:80"])
                text = log.read_text()
                self.assertIn("WARNING: invalid or misspelled MUJINA_API_LISTEN", text)
                self.assertIn("127.0.0.1:80", text)
        # Any invalid entry keeps the listener local, regardless of ordering.
        for entries in (
            ["MUJINA_API_LISTEN=0.0.0.0:80", "MUJINA_API_LISTEN=bad:99999"],
            ["MUJINA_API_LISTEN=bad:99999", "MUJINA_API_LISTEN=0.0.0.0:80"],
        ):
            self.assertEqual(self.run_init("\n".join(entries)), ["MUJINA_API_LISTEN=127.0.0.1:80"])

    def test_valid_listener_addresses_and_commented_typo(self):
        log = self.root / "boot/mujina.log"
        for address in ("127.0.0.1:80", "0.0.0.0:8080", "localhost:80",
                        "miner.local", "[::]:80", "[::1]:65535", "[2001:db8::1]:80"):
            with self.subTest(address=address):
                log.unlink(missing_ok=True)
                settings = '# MUJINA_API_LISTN=bad\nMUJINA_API_LISTEN="' + address + '"\n'
                self.assertEqual(self.run_init(settings), ["MUJINA_API_LISTEN=" + address])
                self.assertNotIn("WARNING: invalid or misspelled", log.read_text())

    def test_startup_log_omits_authority_key(self):
        url = 'sv2://pool-test.invalid:3336/TestAuthorityKeyValue'
        self.run_init('MUJINA_POOL_URL=' + url + chr(10))
        text = (self.root / "boot/mujina.log").read_text()
        self.assertIn('pool: sv2://pool-test.invalid:3336,', text)
        self.assertNotIn('TestAuthorityKeyValue', text)

    def test_startup_log_hides_pool_credentials(self):
        settings = (
            'MUJINA_POOL_URL="stratum+tcp://alice:pa/ss@pool-test.invalid:3333?token=querysecret"\n'
            'MUJINA_POOL_PASS=separate-password\n'
            'MUJINA_FALLBACK_POOL_URL=stratum+tcp://bob:fallbacksecret@backup.invalid:3333\n'
            'MUJINA_FALLBACK_POOL_PASS=fallback-password\n'
        )
        self.run_init(settings)
        text = (self.root / "boot/mujina.log").read_text()
        self.assertIn("pool: stratum+tcp://pool-test.invalid:3333,", text)
        for secret in ("alice", "pa/ss", "querysecret", "separate-password",
                       "bob", "fallbacksecret", "fallback-password"):
            self.assertNotIn(secret, text)

if __name__ == "__main__":
    unittest.main()
