#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Install rebuilt BusyBox and kernel modules into an incremental release image.
import base64, hashlib, subprocess
from pathlib import Path

MODULES = Path("lib/modules/6.18.67")
MODULE_FILES = ("fat.ko", "msdos.ko", "nls_utf8.ko", "scsi_common.ko", "scsi_mod.ko",
                "sd_mod.ko", "vfat.ko", "modules.builtin", "modules.builtin.modinfo")
USB_PACKAGES = ("kmod-usb-common", "kmod-usb-core", "kmod-usb-storage")
USB_FILES = (
    "etc/modules-boot.d/20-usb-common", "etc/modules.d/20-usb-common",
    "etc/modules-boot.d/20-usb-core", "etc/modules.d/20-usb-core",
    "etc/modules-boot.d/usb-storage", "etc/modules.d/usb-storage",
    "lib/modules/6.18.67/usb-storage.ko",
) + tuple(f"lib/apk/packages/{name}.list" for name in USB_PACKAGES)

def read(path):
    return subprocess.check_output(["sudo", "-n", "cat", str(path)])

def apk_hash(data):
    # The installed APK database stores file contents as base64 SHA-1.
    return "Q1" + base64.b64encode(hashlib.sha1(data).digest()).decode()

def update_database(text, changed):
    blocks = text.split("\n\n")
    result = []
    for block in blocks:
        lines = block.split("\n")
        if any(line == "P:" + name for line in lines for name in USB_PACKAGES):
            continue
        for line in lines:
            if line.startswith("D:") and set(line[2:].split()) & set(USB_PACKAGES):
                raise SystemExit("installed package still depends on USB: " + line)
        folder, current = "", None
        for i, line in enumerate(lines):
            if line.startswith("F:"):
                folder = line[2:]
                current = None
            elif line.startswith("R:"):
                current = (folder + "/" + line[2:]).lstrip("/")
            elif line.startswith("Z:") and current in changed:
                lines[i] = "Z:" + apk_hash(changed[current])
        result.append("\n".join(lines))
    return "\n\n".join(result)

def install_components(a, w, fs, install, sudo):
    if (a.busybox is None) != (a.kernel_modules is None):
        raise SystemExit("--busybox and --kernel-modules must be supplied together")
    if a.busybox is None:
        return

    changed = {"bin/busybox": a.busybox.read_bytes()}
    for name in MODULE_FILES:
        src = a.kernel_modules / name
        if not src.is_file():
            raise SystemExit("missing kernel module or metadata: " + str(src))
        changed[(MODULES / name).as_posix()] = src.read_bytes()

    install(a.busybox, fs / "bin/busybox", 0o755)
    for name in MODULE_FILES:
        install(a.kernel_modules / name, fs / MODULES / name)

    # The S9 boots from SD or NAND and uses its onboard Ethernet and serial ports.
    sudo("rm", "-f", *[fs / name for name in USB_FILES])

    # Keep package checksums consistent with the installed files.
    for name in ("etc/config/dropbear", "etc/init.d/dropbear", "lib/preinit/99_10_failsafe_dropbear"):
        changed[name] = read(fs / name)
    static = fs / "lib/apk/packages/dropbear.conffiles_static"
    lines = read(static).decode().splitlines(keepends=True)
    digest = hashlib.sha256(changed["etc/config/dropbear"]).hexdigest()
    for i, line in enumerate(lines):
        if line.startswith("/etc/config/dropbear "):
            lines[i] = f"/etc/config/dropbear {digest}\n"
    static_data = "".join(lines).encode()
    changed["lib/apk/packages/dropbear.conffiles_static"] = static_data

    db = fs / "lib/apk/db/installed"
    database = update_database(read(db).decode(), changed)
    world = fs / "etc/apk/world"
    entries = read(world).decode().splitlines(keepends=True)
    updated = [line for line in entries if line.strip() not in USB_PACKAGES]

    for i, (dest, data) in enumerate(((static, static_data), (db, database.encode()),
                                      (world, "".join(updated).encode()))):
        temp = w / f"package-metadata-{i}"
        temp.write_bytes(data)
        mode = int(subprocess.check_output(["sudo", "-n", "stat", "-c", "%a", str(dest)], text=True), 8)
        install(temp, dest, mode)


def finalize_metadata(w, fs, install, sudo):
    # The full recipe disables per-build signing; refuse older bases with such a key.
    key = fs / "etc/apk/keys/public-key.pem"
    if subprocess.run(["sudo", "-n", "test", "-e", str(key)]).returncode == 0:
        raise SystemExit("base image contains a per-build package key; rebuild with the current recipe")

    # Record the configuration that is actually installed in the final image.
    dropbear = read(fs / "etc/config/dropbear")
    static = fs / "lib/apk/packages/dropbear.conffiles_static"
    digest = hashlib.sha256(dropbear).hexdigest()
    lines = read(static).decode().splitlines(keepends=True)
    static_data = "".join(
        "/etc/config/dropbear " + digest + "\n" if line.startswith("/etc/config/dropbear ") else line
        for line in lines).encode()
    changed = {"etc/config/dropbear": dropbear,
               "lib/apk/packages/dropbear.conffiles_static": static_data}

    db = fs / "lib/apk/db/installed"
    lines = read(db).decode().split("\n")
    folder, current = "", None
    for i, line in enumerate(lines):
        if not line:
            folder, current = "", None
        elif line.startswith("F:"):
            folder = line[2:]
        elif line.startswith("R:"):
            current = (folder + "/" + line[2:]).lstrip("/")
        elif line.startswith("Z:") and current in changed:
            lines[i] = "Z:" + apk_hash(changed[current])

    for i, (dest, data) in enumerate(((static, static_data), (db, "\n".join(lines).encode()))):
        if read(dest) != data:
            temp = w / f"final-metadata-{i}"
            temp.write_bytes(data)
            mode = int(subprocess.check_output(["sudo", "-n", "stat", "-c", "%a", str(dest)], text=True), 8)
            install(temp, dest, mode)
