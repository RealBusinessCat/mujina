#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline tests for build identity detection and fixed filesystem metadata.
import getpass, gzip, io, os, runpy, socket, struct, subprocess, sys, tarfile
import tempfile, unittest, zlib
from pathlib import Path

HERE = Path(__file__).resolve().parent

class BuildReproducibilityTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.repro = runpy.run_path(str(HERE / "image-reproducibility.py"))

    def tearDown(self):
        self.temp.cleanup()

    def check(self, path):
        return subprocess.run([sys.executable, str(HERE / "check-build-identity.py"), str(path)],
                              text=True, capture_output=True)

    def current_user(self):
        user = getpass.getuser()
        if user == "root":
            user = os.environ.get("SUDO_USER", user)
        return user

    def test_neutral_kernel_and_rootfs_pass(self):
        (self.root / "kernel").write_bytes(gzip.compress(b"Linux version 6.18.67 (builder@buildhost)"))
        (self.root / "release").write_text("OpenWrt\n")
        result = self.check(self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_compressed_kernel_with_user_fails(self):
        p = self.root / "kernel"
        p.write_bytes(gzip.compress(("Linux version (" + self.current_user() + "@other)").encode()))
        self.assertEqual(self.check(p).returncode, 1)

    def test_rootfs_archive_with_host_fails(self):
        data = socket.gethostname().encode()
        with tarfile.open(self.root / "files.tar", "w") as t:
            info = tarfile.TarInfo("etc/build")
            info.size = len(data)
            t.addfile(info, io.BytesIO(data))
        self.assertEqual(self.check(self.root).returncode, 1)

    def test_rootfs_home_path_and_symlink_fail(self):
        p = self.root / "link"
        p.symlink_to("/home/" + self.current_user() + "/source")
        self.assertEqual(self.check(self.root).returncode, 1)

    def test_missing_input_fails(self):
        self.assertEqual(self.check(self.root / "missing").returncode, 1)

    def test_tree_times_do_not_follow_links(self):
        outside = self.root / "outside"
        outside.write_text("outside")
        os.utime(outside, (1, 1))
        tree = self.root / "tree"
        tree.mkdir()
        (tree / "link").symlink_to(outside)
        (tree / "file").write_text("inside")
        self.repro["normalize_tree"](tree)
        self.assertEqual((tree / "file").stat().st_mtime, self.repro["EPOCH"])
        self.assertEqual(outside.stat().st_mtime, 1)

    def test_ubifs_uuid_and_checksum(self):
        node = bytearray(4096)
        struct.pack_into("<IIQIB", node, 0, 0x06101831, 0, 0, 4096, 6)
        struct.pack_into("<I", node, 4, zlib.crc32(node[8:]) ^ 0xffffffff)
        p = self.root / "ubifs"
        p.write_bytes(node)
        self.repro["normalize_ubifs"](p)
        result = p.read_bytes()
        self.assertEqual(result[108:124], self.repro["fixed_uuid"]("ubifs").bytes)
        self.assertEqual(struct.unpack_from("<I", result, 4)[0], zlib.crc32(result[8:]) ^ 0xffffffff)
        node[108] ^= 1
        p.write_bytes(node)
        with self.assertRaises(SystemExit):
            self.repro["normalize_ubifs"](p)

    def test_fat_metadata(self):
        b = bytearray(256 * 1024)
        b[510:512] = b"\x55\xaa"
        struct.pack_into("<H", b, 11, 512)
        b[13] = 1
        struct.pack_into("<H", b, 14, 1)
        b[16] = 1
        struct.pack_into("<H", b, 17, 16)
        struct.pack_into("<H", b, 22, 1)
        b[38] = 0x29
        root = 2 * 512
        b[root:root + 11] = b"BOOT    BIN"
        b[root + 11] = 0x20
        p = self.root / "boot.fat"
        p.write_bytes(b)
        self.repro["normalize_fat"](p)
        first = p.read_bytes()
        self.assertEqual(struct.unpack_from("<I", first, 39)[0], self.repro["EPOCH"])
        self.assertNotEqual(first[root + 14:root + 20], bytes(6))
        self.repro["normalize_fat"](p)
        self.assertEqual(p.read_bytes(), first)

    def kernel(self, identity):
        marker = struct.pack("<III", 4, 20, 3) + b"GNU\0"
        vdso = bytearray(128)
        vdso[:6] = b"\x7fELF\x01\x01"
        struct.pack_into("<I", vdso, 32, 88)
        struct.pack_into("<HH", vdso, 46, 40, 1)
        vdso[52:52 + len(marker) + 20] = marker + identity
        return b"kernel prefix" + bytes(vdso) + marker + identity + b"kernel end"

    def test_kernel_build_ids_depend_only_on_shipped_content(self):
        outputs = []
        for i, identity in enumerate((b"a" * 20, b"b" * 20)):
            source = Path(self.temp.name) / f"source-{i}.gz"
            output = Path(self.temp.name) / f"output-{i}.gz"
            source.write_bytes(gzip.compress(self.kernel(identity), mtime=123))
            self.repro["normalize_kernel"](source, output)
            outputs.append(output.read_bytes())
        self.assertEqual(outputs[0], outputs[1])
        self.assertNotIn(b"a" * 20, gzip.decompress(outputs[0]))
        again = Path(self.temp.name) / "again.gz"
        again_source = Path(self.temp.name) / "output-0.gz"
        self.repro["normalize_kernel"](again_source, again)
        self.assertEqual(outputs[0], again.read_bytes())

    def test_kernel_without_build_ids_fails(self):
        source = Path(self.temp.name) / "source.gz"
        source.write_bytes(gzip.compress(b"not a kernel", mtime=0))
        with self.assertRaises(SystemExit):
            self.repro["normalize_kernel"](source, Path(self.temp.name) / "output.gz")

    def keys(self, tree):
        return subprocess.run(["sh", str(HERE / "check-build-keys.sh"), str(tree)],
                              text=True, capture_output=True)

    def test_build_tree_without_signing_keys_passes(self):
        tree = Path(self.temp.name) / "clean-tree"
        tree.mkdir()
        (tree / ".config").write_text("CONFIG_SIGNED_PACKAGES=n\n")
        result = self.keys(tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_build_tree_with_signing_key_fails(self):
        for name in ("private-key.pem", "public-key.pem", "key-build"):
            with self.subTest(name=name):
                tree = Path(self.temp.name) / ("tree-" + name)
                tree.mkdir()
                (tree / name).write_text("test key\n")
                result = self.keys(tree)
                self.assertEqual(result.returncode, 1)
                self.assertIn(name, result.stderr)

    def test_build_image_runs_key_check_after_openwrt_build(self):
        text = (HERE / "build-image.sh").read_text()
        check = text.index('check-build-keys.sh" "$TREE"')
        self.assertGreater(check, text.index('make -j"$JOBS"'))
        self.assertLess(check, text.index('gzip -dc "$IMG"'))

    def test_nand_uboot_full_config_contains_fragment(self):
        full = (HERE.parent / "u-boot" / "nand-boot.full.config").read_text().splitlines()
        # Kconfig drops these geometry options for this board (ONFI detection is used);
        # the hardware-tested build resolved them the same way.
        dropped = ("CONFIG_SYS_NAND_PAGE_SIZE=", "CONFIG_SYS_NAND_OOBSIZE=", "CONFIG_SYS_NAND_PAGE_COUNT=")
        for line in (HERE.parent / "u-boot" / "nand-boot.config").read_text().splitlines():
            if line.startswith(dropped):
                self.assertFalse(any(x.startswith(line.split("=")[0] + "=") for x in full))
            elif line.startswith("CONFIG_") or line.endswith(" is not set"):
                self.assertIn(line, full)

    def test_source_builds_have_pinned_hashes(self):
        pins = {"guard/mujina-s9-guard.arm.sha256": ["mujina-s9-guard.arm"],
                "u-boot/nand-boot.sha256": ["boot.bin", "u-boot.img"]}
        for path, names in pins.items():
            lines = (HERE.parent / path).read_text().split("\n")
            found = [line.split("  ")[1] for line in lines if line]
            self.assertEqual(found, names)
            for line in lines:
                if line:
                    self.assertRegex(line, "^[0-9a-f]{64}  ")

    def test_build_image_builds_guard_and_nand_uboot_from_source(self):
        text = (HERE / "build-image.sh").read_text()
        self.assertIn('make -j"$JOBS" tools/install toolchain/install', text)
        self.assertIn('arm CROSS="$OWRT_TC-gcc', text)
        self.assertIn("mujina-s9-guard.arm.sha256", text)
        self.assertIn("build-nand-uboot.sh", text)
        self.assertLess(text.index("tools/install toolchain/install"), text.index('arm CROSS="$OWRT_TC-gcc'))
        script = (HERE.parent / "u-boot" / "build-nand-uboot.sh").read_text()
        for needle in ("nand-boot.full.config", "nand-boot.sha256", "SOURCE_DATE_EPOCH", "(Debian 14.2.0-19) 14.2.0"):
            self.assertIn(needle, script)

if __name__ == "__main__":
    unittest.main()
