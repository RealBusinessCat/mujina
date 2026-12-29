#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# Fail if a kernel, extracted root filesystem or SD image contains the build
# machine's user or host name. Gzip, XZ and ZIP contents are also examined.
# Usage: check-build-identity.py [--image] PATH [PATH ...]
import argparse, getpass, gzip, io, lzma, os, re, socket, struct, subprocess
import sys, tarfile, tempfile, zipfile, zlib
from pathlib import Path

def pattern():
    user = getpass.getuser()
    # verify-image runs under sudo; the original account is the build user.
    if user == "root" and os.environ.get("SUDO_USER"):
        user = os.environ["SUDO_USER"]
    host = socket.gethostname()
    patterns = []
    for name in sorted({host, host.split(".")[0]} - {""}):
        patterns.append(rb"(?<![A-Za-z0-9])" + re.escape(name.encode()) + rb"(?![A-Za-z0-9])")
    # Root is the ordinary account inside the target image.
    if user and user != "root":
        u = re.escape(user.encode())
        # An account name can also be an ordinary word. Match it as a build
        # identity, home directory, or complete binary string.
        patterns += [
            rb"(?<![A-Za-z0-9_.+-])" + u + rb"@[A-Za-z0-9]",
            rb"/(?:home|Users)/" + u + rb"(?![A-Za-z0-9_.-])",
            rb"\x00" + u + rb"\x00",
            rb"(?:USER|LOGNAME|USERNAME|BUILD_USER)[=]" + u + rb"(?![A-Za-z0-9_.-])",
        ]
    if not patterns:
        patterns.append(rb"(?!)")
    return re.compile(b"|".join(patterns))

class Scanner:
    def __init__(self):
        self.pattern = pattern()
        self.problems = []
        self.count = 0

    def scan(self, label, data, depth=0):
        self.count += 1
        hit = self.pattern.search(data)
        hit_name = self.pattern.search(os.fsencode(label))
        if hit or hit_name:
            self.problems.append(f"{label}: contains a build machine identifier")
        if depth >= 4:
            return
        # FIT images store the kernel as a gzip stream after other device-tree data.
        streams = []
        if data.startswith(b"\xd0\x0d\xfe\xed") and label.endswith("fit.itb"):
            with tempfile.TemporaryDirectory(prefix="mujina-identity-") as temp:
                fit = Path(temp) / "fit.itb"
                fit.write_bytes(data)
                for i, name in enumerate(("kernel", "dtb")):
                    dest = Path(temp) / name
                    subprocess.run(["dumpimage", "-T", "flat_dt", "-p", str(i), "-o", str(dest), str(fit)],
                                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
                    self.scan(label + "/" + name, dest.read_bytes(), depth + 1)
            return
        if data.startswith(b"\x1f\x8b"):
            streams.append(gzip.decompress(data))
        elif data.startswith(b"\xfd7zXZ\x00"):
            streams.append(lzma.decompress(data))
        elif data.startswith(b"PK\x03\x04"):
            with zipfile.ZipFile(io.BytesIO(data)) as z:
                for item in z.infolist():
                    if not item.is_dir():
                        self.scan(label + "/" + item.filename, z.read(item), depth + 1)
        for stream in streams:
            self.scan(label + " (decompressed)", stream, depth + 1)
        if len(data) >= 512 and data[257:262] == b"ustar":
            with tarfile.open(fileobj=io.BytesIO(data)) as t:
                for item in t:
                    if item.isfile():
                        self.scan(label + "/" + item.name, t.extractfile(item).read(), depth + 1)

    def path(self, path, prefix=""):
        path = Path(path)
        if path.is_symlink():
            self.scan(prefix + path.name, os.fsencode(os.readlink(path)))
        elif path.is_dir():
            def fail(error):
                raise error
            for base, dirs, files in os.walk(path, onerror=fail):
                dirs.sort()
                for name in sorted(dirs + files):
                    p = Path(base) / name
                    label = prefix + path.name + "/" + p.relative_to(path).as_posix()
                    if p.is_symlink():
                        self.scan(label, os.fsencode(os.readlink(p)))
                    elif p.is_dir():
                        if self.pattern.search(os.fsencode(label)):
                            self.problems.append(label + ": name contains a build machine identifier")
                    elif p.is_file():
                        self.scan(label, p.read_bytes())
        elif path.is_file():
            self.scan(prefix + path.name, path.read_bytes())
        else:
            raise ValueError(f"input does not exist or is not a regular file: {path}")

    def image(self, image):
        image = Path(image).resolve()
        with image.open("rb") as f:
            mbr = f.read(512)
        if len(mbr) != 512 or mbr[510:] != b"\x55\xaa":
            raise ValueError("not an SD disk image")
        boot_start = struct.unpack_from("<I", mbr, 454)[0] * 512
        root_start = struct.unpack_from("<I", mbr, 470)[0] * 512
        boot = f"{image}@@{boot_start}"
        with tempfile.TemporaryDirectory(prefix="mujina-identity-") as temp:
            temp = Path(temp)
            (temp / "boot").mkdir()
            subprocess.run(["mcopy", "-s", "-n", "-i", boot, "::*", str(temp / "boot")], check=True)
            subprocess.run(["unsquashfs", "-q", "-no-xattrs", "-no-progress", "-o", str(root_start),
                            "-d", str(temp / "rootfs"), str(image)], check=True,
                           stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            self.path(temp / "boot")
            self.path(temp / "rootfs")
            nand = temp / "boot/nand/rootfs.ubi"
            if nand.is_file():
                scan_ubi(self, nand.read_bytes())

def scan_ubi(scanner, data):
    # Reassemble NAND files so compressed scripts and archives are decoded too.
    files, names = {}, {}
    for block in range(0, len(data), 131072):
        # Only read logical volume 0;UBI stores its own layout in other blocks.
        if data[block:block + 4] != b"UBI#" or struct.unpack_from(">I", data, block + 2056)[0] != 0:
            continue
        pos = block + 4096
        end = min(block + 131072, len(data))
        while pos + 24 <= end:
            magic, _, _, length, kind = struct.unpack_from("<IIQIB", data, pos)
            if magic != 0x06101831:
                break
            if length < 24 or pos + length > end:
                raise ValueError("invalid UBIFS node")
            node = data[pos:pos + length]
            if kind == 1:
                inum, key = struct.unpack_from("<II", node, 24)
                comp = struct.unpack_from("<H", node, 44)[0]
                payload = node[48:]
                if comp == 2:
                    payload = zlib.decompress(payload, -11)
                elif comp != 0:
                    raise ValueError("unsupported UBIFS compression")
                files.setdefault(inum, {})[key & 0x1fffffff] = payload
            elif kind == 2:
                inum = struct.unpack_from("<Q", node, 40)[0]
                size = struct.unpack_from("<H", node, 50)[0]
                names[inum] = node[56:56 + size].decode(errors="replace")
            elif kind == 0 and len(node) > 160:
                # Symbolic-link targets and extended attributes are stored inline.
                inum = struct.unpack_from("<I", node, 24)[0]
                scanner.scan(f"NAND/inode-{inum}", node[160:])
            pos += (length + 7) & ~7
    if not files:
        raise ValueError("no UBIFS files found in NAND payload")
    for inum in sorted(files.keys() | names.keys()):
        data = b"".join(files.get(inum, {})[k] for k in sorted(files.get(inum, {})))
        scanner.scan(f"NAND/{names.get(inum, str(inum))}", data)

def main():
    ap = argparse.ArgumentParser(description="Check built files for build machine identifiers.")
    ap.add_argument("--image", action="store_true", help="inputs are complete SD or restore images")
    ap.add_argument("paths", nargs="+", type=Path)
    a = ap.parse_args()
    s = Scanner()
    try:
        for p in a.paths:
            if a.image:
                s.image(p)
            else:
                s.path(p)
    except (OSError, ValueError, EOFError, subprocess.SubprocessError, tarfile.TarError,
            zipfile.BadZipFile, lzma.LZMAError) as e:
        print(f"build identity check failed: {e}")
        return 1
    for p in s.problems:
        print(p)
    if s.problems:
        print(f"build identity check: {len(s.problems)} problem(s)")
        return 1
    print(f"build identity check: passed ({s.count} items)")
    return 0

if __name__ == "__main__":
    sys.exit(main())
