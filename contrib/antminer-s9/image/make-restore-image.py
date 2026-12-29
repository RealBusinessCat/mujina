#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
# Create a separate private restore-card image from an RC3 SD image.
# Usage: make-restore-image.py RC3_IMAGE NEW_RESTORE_IMAGE
import importlib.util
import os
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

if len(sys.argv) != 3:
    raise SystemExit("usage: make-restore-image.py RC3_IMAGE NEW_RESTORE_IMAGE")
src, dst = Path(sys.argv[1]), Path(sys.argv[2])
os.umask(0o077)
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "image_reproducibility", Path(__file__).resolve().parent / "image-reproducibility.py")
repro = importlib.util.module_from_spec(spec)
spec.loader.exec_module(repro)

with src.open("rb") as f:
    mbr = bytearray(f.read(512))
if mbr[510:512] != b"\x55\xaa":
    raise SystemExit("source image has no MBR signature")
p2_start, p2_size = struct.unpack_from("<II", mbr, 446 + 16 + 8)
if (p2_start, p2_size) != (135168, 524288) or any(mbr[478:510]):
    raise SystemExit("source image does not have the expected RC3 partition table")

# Start after all space reserved for partition 2 and its saved overlay.
start = p2_start + p2_size
size = 320 * 1024 * 1024 // 512
if src.stat().st_size > start * 512:
    raise SystemExit("source image extends into the new partition")

mkfs = shutil.which("mkfs.ext4") or shutil.which("mkfs.ext4", path="/usr/sbin:/sbin")
if not mkfs:
    raise SystemExit("mkfs.ext4 is required")

with tempfile.TemporaryDirectory(prefix="mujina-restore-") as temp:
    fs = Path(temp) / "data.ext4"
    with fs.open("wb") as f:
        f.truncate(size * 512)
    subprocess.run([mkfs, "-q", "-F", "-L", "nanddata",
                    "-U", str(repro.fixed_uuid("restore-ext4")),
                    "-E", f"hash_seed={repro.fixed_uuid('restore-ext4-hash')}",
                    str(fs)], check=True, env=repro.environment())
    # Linux partition; mark CHS as unused because the layout uses LBA.
    mbr[478:494] = struct.pack("<B3sB3sII", 0, b"\xfe\xff\xff", 0x83, b"\xfe\xff\xff", start, size)
    with dst.open("xb") as out, src.open("rb") as source:
        shutil.copyfileobj(source, out)
        out.seek(0)
        out.write(mbr)
        out.truncate((start + size) * 512)
        out.seek(start * 512)
        with fs.open("rb") as data:
            while chunk := data.read(1024 * 1024):
                if chunk.count(0) == len(chunk):
                    out.seek(len(chunk), os.SEEK_CUR)
                else:
                    out.write(chunk)
os.chmod(dst, 0o600)
print(f"Created {dst} with an empty 320 MiB ext4 partition.")
