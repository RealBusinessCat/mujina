#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Fixed metadata shared by the image packaging and restore-image scripts.
import datetime, hashlib, os, struct, sys, uuid
from pathlib import Path

# Commit time of the pinned OpenWrt source, b46cd5b9d451.
EPOCH = 1797441308
UBI_SEQUENCE = 1

def fixed_uuid(purpose):
    # Derive distinct, stable identifiers without using random or host data.
    return uuid.UUID(bytes=hashlib.sha256(("mujina-s9-" + purpose).encode()).digest()[:16], version=4)

def environment():
    env = dict(os.environ)
    env.update(SOURCE_DATE_EPOCH=str(EPOCH), E2FSPROGS_FAKE_TIME=str(EPOCH),
               LC_ALL="C", LANG="C", TZ="UTC", PYTHONHASHSEED="0")
    return env

def normalize_tree(root):
    # Set every entry's time without following symbolic links.
    root = Path(root)
    os.utime(root, (EPOCH, EPOCH), follow_symlinks=False)
    for base, dirs, files in os.walk(root):
        for name in dirs + files:
            os.utime(os.path.join(base, name), (EPOCH, EPOCH), follow_symlinks=False)

def normalize_fat(path):
    # FAT16 is the format used by the S9 boot partition.
    p = Path(path)
    b = bytearray(p.read_bytes())
    u16 = lambda o: struct.unpack_from("<H", b, o)[0]
    bps, spc, reserved = u16(11), b[13], u16(14)
    fats, root_entries, fat_size = b[16], u16(17), u16(22)
    if b[:3] not in (b"\xeb\x3c\x90", b"\xeb\x3e\x90", b"\xeb\x58\x90") and b[510:512] != b"\x55\xaa":
        raise SystemExit("boot partition is not a FAT filesystem")
    if b[510:512] != b"\x55\xaa" or not fat_size or not root_entries or b[38] != 0x29:
        raise SystemExit("expected a FAT16 boot partition with an extended boot sector")
    struct.pack_into("<I", b, 39, EPOCH)
    fat = reserved * bps
    root = fat + fats * fat_size * bps
    cluster_size = spc * bps
    data = root + ((root_entries * 32 + bps - 1) // bps) * bps

    t = datetime.datetime.fromtimestamp(EPOCH, datetime.timezone.utc)
    date = ((t.year - 1980) << 9) | (t.month << 5) | t.day
    time = (t.hour << 11) | (t.minute << 5) | (t.second // 2)

    def scan(blocks):
        for start, size in blocks:
            for o in range(start, start + size, 32):
                first = b[o]
                if first == 0:
                    break
                if b[o + 11] == 0x0f:
                    continue  # Long-name entries contain no timestamps.
                # Deleted entries also retain timestamps; normalize those too.
                b[o + 13] = (t.second % 2) * 100
                struct.pack_into("<HHH", b, o + 14, time, date, date)
                struct.pack_into("<HH", b, o + 22, time, date)
                if first != 0xe5 and b[o + 11] & 0x10 and b[o:o + 11] not in (
                        b".          ", b"..         "):
                    cluster = u16(o + 26)
                    seen = set()
                    blocks_child = []
                    while 2 <= cluster < 0xfff8:
                        if cluster in seen:
                            raise SystemExit("loop in FAT directory")
                        seen.add(cluster)
                        start_child = data + (cluster - 2) * cluster_size
                        if start_child + cluster_size > len(b):
                            raise SystemExit("FAT directory is outside the boot partition")
                        blocks_child.append((start_child, cluster_size))
                        cluster = u16(fat + 2 * cluster)
                    scan(blocks_child)
    scan([(root, root_entries * 32)])
    p.write_bytes(b)

def ubifs_crc(data):
    # UBIFS uses CRC-32 without the initial inversion used by zlib.
    import zlib
    return zlib.crc32(data) ^ 0xffffffff

def normalize_ubifs(path):
    # The unsigned UBIFS superblock is the first node of the filesystem.
    p = Path(path)
    with p.open("r+b") as f:
        header = f.read(24)
        magic, crc, _, length, kind = struct.unpack_from("<IIQIB", header)
        if magic != 0x06101831 or kind != 6 or length != 4096:
            raise SystemExit("unexpected UBIFS superblock")
        f.seek(0)
        node = bytearray(f.read(length))
        if ubifs_crc(node[8:]) != crc:
            raise SystemExit("invalid UBIFS superblock checksum")
        node[108:124] = fixed_uuid("ubifs").bytes
        struct.pack_into("<I", node, 4, ubifs_crc(node[8:]))
        f.seek(0)
        f.write(node)

def normalize_kernel(source, destination):
    # Linker IDs also hash debug information, which records the build directory.
    # Derive both IDs only from the stripped kernel that is actually shipped.
    import gzip
    data = bytearray(gzip.decompress(Path(source).read_bytes()))
    marker = struct.pack("<III", 4, 20, 3) + b"GNU\0"
    offsets = []
    start = 0
    while True:
        found = data.find(marker, start)
        if found < 0:
            break
        offset = found + len(marker)
        if offset + 20 > len(data):
            raise SystemExit("truncated kernel build ID")
        offsets.append(offset)
        start = offset + 20
    if len(offsets) != 2:
        raise SystemExit(f"expected two kernel build IDs (vDSO and kernel), found {len(offsets)}")
    for offset in offsets:
        data[offset:offset + 20] = bytes(20)
    # The first ID belongs to the embedded vDSO; the second belongs to the kernel.
    vdso = data.rfind(b"\x7fELF", max(0, offsets[0] - 65536), offsets[0])
    if vdso is None or vdso < 0:
        raise SystemExit("kernel vDSO not found")
    header = data[vdso:vdso + 52]
    if len(header) != 52 or header[:6] != b"\x7fELF\x01\x01":
        raise SystemExit("unexpected kernel vDSO format")
    section_offset = struct.unpack_from("<I", header, 32)[0]
    section_size, section_count = struct.unpack_from("<HH", header, 46)
    end = vdso + section_offset + section_size * section_count
    if not vdso <= offsets[0] < offsets[0] + 20 <= end <= offsets[1] < len(data):
        raise SystemExit("unexpected kernel vDSO layout")
    vdso_id = hashlib.sha1(data[vdso:end]).digest()
    data[offsets[0]:offsets[0] + 20] = vdso_id
    kernel_id = hashlib.sha1(b"mujina-s9-kernel\0" + data).digest()
    data[offsets[1]:offsets[1] + 20] = kernel_id
    Path(destination).write_bytes(gzip.compress(bytes(data), compresslevel=9, mtime=0))


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] != "--normalize-tree":
        raise SystemExit("usage: image-reproducibility.py --normalize-tree DIRECTORY")
    normalize_tree(sys.argv[2])
