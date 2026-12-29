#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 RealBusinessCat and Mujina contributors
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# Package a complete SD + NAND image by patching an existing SD image.
# This avoids rebuilding all of OpenWrt. Needs sudo to preserve file ownership.
import argparse, hashlib, importlib.util, os, re, shutil, struct, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
CONTRIB = HERE.parent
sys.dont_write_bytecode = True
_spec = importlib.util.spec_from_file_location("image_reproducibility", HERE / "image-reproducibility.py")
repro = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(repro)

def run(*args, **kw):
    # sudo resets PATH, so resolve the privileged command to an absolute path.
    args = list(args)
    if len(args) > 2 and args[0] == "sudo" and args[1] == "-n":
        args[2] = shutil.which(str(args[2])) or args[2]
        # sudo clears the environment; pass the fixed packaging settings explicitly.
        args[2:2] = [shutil.which("env") or "/usr/bin/env",
                     f"SOURCE_DATE_EPOCH={repro.EPOCH}", "LC_ALL=C", "LANG=C", "TZ=UTC"]
    kw.setdefault("env", repro.environment())
    subprocess.run([str(a) for a in args], check=True, **kw)

def sudo(*args):
    run("sudo", "-n", *args)

def install(src, dst, mode=0o644):
    sudo("mkdir", "-p", dst.parent)
    sudo("install", "-o", "0", "-g", "0", "-m", format(mode, "04o"), src, dst)

def sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()

def update_dt(dts):
    # Same NAND layout as openwrt/patches-linux/0010-dts-antminer-s9-mujina-fpga.patch.
    parts = [
        ("boot", 0x0, 0x100000), ("uboot", 0x100000, 0x200000),
        ("u-boot-env", 0x300000, 0x100000), ("fpga", 0x400000, 0x400000),
        ("kernel", 0x800000, 0x1000000), ("rootfs", 0x1800000, 0xe800000),
    ]
    entries = "".join(
        f"""
					partition@{off:x} {{
						label = "{name}";
						reg = <0x{off:x} 0x{size:x}>;
					}};""" for name, off, size in parts)
    node = f"""nand-controller@0,0 {{
				compatible = "arm,pl353-nand-r2p1";
				reg = <0x00 0x00 0x1000000>;
				#address-cells = <0x01>;
				#size-cells = <0x00>;
				status = "okay";

				nand@0 {{
					reg = <0x00>;
					nand-ecc-mode = "on-die";
					nand-on-flash-bbt;

					partitions {{
						compatible = "fixed-partitions";
						#address-cells = <0x01>;
						#size-cells = <0x01>;
{entries}
					}};
				}};
			}};"""
    old = re.compile(
        r"nand-controller@0,0 \{\s*compatible = \"arm,pl353-nand-r2p1\";\s*"
        r"reg = <0x00 0x00 0x1000000>;\s*status = \"disabled\";\s*"
        r"nand@0 \{\s*reg = <0x00>;\s*\};\s*\};")
    if len(old.findall(dts)) == 1:
        dts = old.sub(lambda m: node, dts)
    elif dts.count('label = "u-boot-env";') != 1:
        raise SystemExit("unexpected NAND controller in the base device tree")
    dts, n = re.subn(r"fclk-enable = <0x0?[13]>;", "fclk-enable = <0x03>;", dts)
    if n != 1:
        raise SystemExit("unexpected FPGA clock setting in the base device tree")
    return dts

def main():
    ap = argparse.ArgumentParser(description="Package an SD image with NAND installation payloads.")
    for name in ("base", "miner", "guard", "kernel", "fpga", "nand-boot", "mtd-tools", "out", "ssh-keys"):
        ap.add_argument("--" + name, required=True, type=lambda p: Path(p).resolve())
    ap.add_argument("--busybox", type=lambda p: Path(p).resolve(),
                    help="replacement stripped BusyBox executable")
    ap.add_argument("--kernel-modules", type=lambda p: Path(p).resolve(),
                    help="flat folder of stripped kernel modules; removes USB packages")
    ap.add_argument("--work", required=True, type=lambda p: Path(p).resolve(),
                    help="existing folder for temporary files")
    ap.add_argument("--name", default="mujina-s9-release-20261229.img",
                    help="output image filename")
    a = ap.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*[.]img", a.name):
        ap.error("--name must be a simple .img filename")
    os.umask(0o077)
    os.environ.update(repro.environment())
    os.environ["PATH"] += ":/usr/local/sbin:/usr/sbin:/sbin"

    for tool in ("unsquashfs", "mksquashfs", "mkfs.ubifs", "ubinize", "mkimage",
                  "dumpimage", "dtc", "mcopy", "mmd", "sudo"):
        if not shutil.which(tool):
            raise SystemExit("missing tool: " + tool)
    image = a.out / a.name
    if image.exists():
        raise SystemExit("output already exists: " + str(image))
    a.out.mkdir(parents=True, exist_ok=True)
    a.out.chmod(0o700)
    w = Path(tempfile.mkdtemp(prefix="mujina-package-", dir=a.work))
    try:
        package(a, w, image)
    finally:
        # Only remove the temporary folder created by this run.
        subprocess.run(["sudo", "-n", "rm", "-rf", "--", str(w)], check=False)

def package(a, w, image):
    p1, p2 = 1048576, 69206016
    with open(a.base, "rb") as f:
        mbr = f.read(512)
        if mbr[510:512] != b"\x55\xaa" or struct.unpack_from("<I", mbr, 454)[0] * 512 != p1 \
                or struct.unpack_from("<I", mbr, 470)[0] * 512 != p2:
            raise SystemExit("base image does not have the expected SD partition layout")
        f.seek(p1)
        boot = f.read(p2 - p1)
        f.seek(p2)
        root = f.read()
        f.seek(0)
        prefix = f.read(p1)
    (w / "p1.fat").write_bytes(boot[:67108864])
    (w / "old.sqfs").write_bytes(root)
    gap = boot[67108864:]
    fat = str(w / "p1.fat")
    fs = w / "rootfs"
    sudo("unsquashfs", "-q", "-d", fs, w / "old.sqfs")

    # Install the same overlay files as the full build.
    overlay = HERE / "rootfs"
    for src in sorted(overlay.rglob("*")):
        if src.is_file():
            rel = src.relative_to(overlay)
            mode = src.stat().st_mode & 0o777
            # Git does not preserve non-executable private file modes.
            if rel.as_posix() in ("etc/config/dropbear", "etc/mujina-default-root-hash"):
                mode = 0o600
            install(src, fs / rel, mode)
    install(a.miner, fs / "usr/bin/mujina-minerd", 0o755)
    install(a.guard, fs / "usr/bin/mujina-s9-guard", 0o755)
    # Remove the compiler comment section, as in the tested release image.
    shutil.copyfile(a.ssh_keys, w / "mujina-s9-keys")
    names = ("armv7l-linux-musleabihf-objcopy", "arm-openwrt-linux-muslgnueabi-objcopy", "llvm-objcopy")
    objcopy = next((shutil.which(n) for n in names if shutil.which(n)), None)
    if not objcopy:
        raise SystemExit("missing ARM objcopy tool: " + " or ".join(names))
    run(objcopy, "-R", ".comment", w / "mujina-s9-keys")
    install(w / "mujina-s9-keys", fs / "usr/bin/mujina-s9-keys", 0o755)
    # Remove the RC2 setup service if an older image is used as the base.
    sudo("rm", "-f", fs / "usr/bin/mujina-s9-setup", fs / "etc/init.d/mujina-setup",
         fs / "etc/rc.d/S13mujina-setup", fs / "etc/rc.d/K10mujina-setup")
    install(CONTRIB / "pin-mac.sh", fs / "usr/sbin/pin-mac.sh", 0o755)
    install(CONTRIB / "install-nand.sh", fs / "usr/sbin/install-nand.sh", 0o755)
    sudo("ln", "-sf", "install-nand.sh", fs / "usr/sbin/mujina-install-nand")
    for name in ("flash_erase", "nandwrite", "nanddump", "ubiattach", "ubidetach"):
        install(a.mtd_tools / name, fs / "usr/sbin" / name, 0o755)
    install(a.mtd_tools / "COPYING", fs / "usr/share/licenses/mtd-utils/COPYING")

    # Keep license and attribution files with the installed binaries.
    repo = CONTRIB.parent.parent
    install(repo / "NOTICE", fs / "usr/share/licenses/mujina-s9/NOTICE")
    install(repo / "LICENSE", fs / "usr/share/licenses/mujina-s9/LICENSE")
    # Keep the license directory permissions used by the tested release.
    sudo("chmod", "0700", fs / "usr/share/licenses", fs / "usr/share/licenses/mujina-s9",
         fs / "usr/share/licenses/mtd-utils")

    # Set the default root password hash before writing the image; ship no SSH keys.
    shadow = subprocess.check_output(["sudo", "-n", "cat", str(fs / "etc/shadow")], text=True)
    lines = shadow.splitlines()
    if sum(line.startswith("root:") for line in lines) != 1:
        raise SystemExit("base image has no single root shadow entry")
    default_hash = (HERE / "rootfs/etc/mujina-default-root-hash").read_text().strip()
    if not re.fullmatch(r"\$6\$[./0-9A-Za-z]{1,16}\$[./0-9A-Za-z]{86}", default_hash):
        raise SystemExit("invalid default root password hash")
    locked = []
    for line in lines:
        fields = line.split(":")
        if fields[0] == "root":
            # Older recipe versions omitted the empty last-change field.
            if len(fields) == 8:
                fields.insert(2, "")
            if len(fields) != 9:
                raise SystemExit("unexpected root shadow entry format")
            fields[1] = default_hash
        locked.append(":".join(fields))
    (w / "shadow").write_text("\n".join(locked) + "\n")
    install(w / "shadow", fs / "etc/shadow", 0o600)
    sudo("rm", "-f", fs / "etc/shadow-", fs / "etc/dropbear/authorized_keys",
         fs / "etc/mujina-setup-done", fs / "boot/setup-code.txt", fs / "boot/authorized_keys",
         fs / "tmp/mujina-setup-started")

    # Import beside this script without leaving bytecode in the source tree.
    sys.dont_write_bytecode = True
    spec = importlib.util.spec_from_file_location("package_components", HERE / "package-components.py")
    components = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(components)
    components.install_components(a, w, fs, install, sudo)
    components.finalize_metadata(w, fs, install, sudo)

    # Reuse or replace the kernel, and update its device tree.
    run("mcopy", "-o", "-i", fat, "::fit.itb", w / "old.itb")
    run("dumpimage", "-T", "flat_dt", "-p", "1", "-o", w / "board.dtb", w / "old.itb",
        stdout=subprocess.DEVNULL)
    run("dtc", "-q", "-I", "dtb", "-O", "dts", "-o", w / "board.dts", w / "board.dtb")
    (w / "board.dts").write_text(update_dt((w / "board.dts").read_text()))
    run("dtc", "-q", "-I", "dts", "-O", "dtb", "-o", w / "board.dtb", w / "board.dts")
    repro.normalize_kernel(a.kernel, w / "kernel.gz")
    (w / "fit.its").write_text("""/dts-v1/;
/ {
    description = "ARM OpenWrt FIT - Mujina S9";
    #address-cells = <1>;
    images {
        kernel-1 {
            description = "ARM OpenWrt Linux-6.18.67";
            data = /incbin/("kernel.gz");
            type = "kernel";
            arch = "arm";
            os = "linux";
            compression = "gzip";
            load = <0x00008000>;
            entry = <0x00008000>;
            hash-1 { algo = "crc32"; };
            hash-2 { algo = "sha1"; };
        };
        fdt-1 {
            description = "ARM OpenWrt bitmain_zynq-antminer-s9 device tree blob";
            data = /incbin/("board.dtb");
            type = "flat_dt";
            arch = "arm";
            compression = "none";
            hash-1 { algo = "crc32"; };
            hash-2 { algo = "sha1"; };
        };
    };
    configurations {
        default = "config-1";
        config-1 {
            description = "OpenWrt bitmain_zynq-antminer-s9";
            kernel = "kernel-1";
            fdt = "fdt-1";
        };
    };
};
""")
    run("mkimage", "-q", "-f", w / "fit.its", w / "fit.itb", stdout=subprocess.DEVNULL)

    sudo("python3", HERE / "image-reproducibility.py", "--normalize-tree", fs)
    # mksquashfs rejects explicit time options together with SOURCE_DATE_EPOCH.
    # The environment sets its creation time; the files were normalized above.
    run("sudo", "-n", "mksquashfs", fs, w / "root.sqfs", "-comp", "xz", "-Xbcj", "arm",
        "-b", "256K", "-noappend", "-no-progress", "-processors", "4", stdout=subprocess.DEVNULL)

    # NAND keeps its settings in the writable UBIFS /boot directory.
    nandfs = w / "nandfs"
    sudo("cp", "-a", fs, nandfs)
    # Miner settings can contain pool passwords and are readable only by root.
    install(HERE / "boot/mujina.env", nandfs / "boot/mujina.env", mode=0o600)
    install(HERE / "boot/README.txt", nandfs / "boot/README.txt")
    sudo("python3", HERE / "image-reproducibility.py", "--normalize-tree", nandfs)
    run("sudo", "-n", "mkfs.ubifs", "-q", "-r", nandfs, "-m", "2048", "-e", "126976",
        "-c", "1800", "-F", "-x", "zlib", "-o", w / "rootfs.ubifs")

    # Return only the generated filesystem images to the invoking user.
    for generated in (w / "root.sqfs", w / "rootfs.ubifs"):
        sudo("chown", f"{os.getuid()}:{os.getgid()}", generated)
    repro.normalize_ubifs(w / "rootfs.ubifs")

    nand = w / "nand"
    nand.mkdir()
    (w / "ubinize.cfg").write_text(
        "[ubifs]\nmode=ubi\nimage=" + str(w / "rootfs.ubifs") +
        "\nvol_id=0\nvol_type=dynamic\nvol_name=rootfs\nvol_flags=autoresize\n")
    run("ubinize", "-o", nand / "rootfs.ubi", "-m", "2048", "-p", "128KiB", "-s", "2048", "-Q", str(repro.UBI_SEQUENCE),
        w / "ubinize.cfg")
    for name in ("boot.bin", "u-boot.img"):
        shutil.copyfile(a.nand_boot / name, nand / name)
    shutil.copyfile(a.fpga, nand / "system.bit.gz")
    shutil.copyfile(w / "fit.itb", nand / "fit.itb")

    limits = {"boot.bin": 1 << 20, "u-boot.img": 2 << 20, "system.bit.gz": 2 << 20,
              "fit.itb": 8 << 20, "rootfs.ubi": 0xe800000}
    sums = []
    for name, limit in limits.items():
        if (nand / name).stat().st_size > limit:
            raise SystemExit(name + " is too large for its NAND partition")
        sums.append(sha(nand / name) + "  " + name + "\n")
    (nand / "SHA256SUMS").write_text("".join(sums))

    for name in ("README.txt", "mujina.env"):
        run("mcopy", "-o", "-i", fat, HERE / "boot" / name, "::" + name)
    run("mcopy", "-o", "-i", fat, HERE / "openwrt/files-uboot/uEnv-mujina.txt", "::uEnv.txt")
    run("mcopy", "-o", "-i", fat, w / "fit.itb", "::fit.itb")
    run("mcopy", "-o", "-i", fat, a.fpga, "::system.bit.gz")

    # Remove old NAND payloads, keys and device-specific files if the base had any.
    listing = subprocess.check_output(["mdir", "-b", "-i", fat, "::"], text=True)
    present = {line.strip()[3:].lower() for line in listing.splitlines()}
    if "nand" in present:
        run("mdeltree", "-i", fat, "::nand")
    for name in ("authorized_keys", "setup-code.txt", "mac-address.txt", "boot.log", "boot-prev.log", "mujina.log", "uboot.env"):
        if name in present:
            run("mdel", "-i", fat, "::" + name)
    run("mmd", "-i", fat, "::nand")
    for f in sorted(nand.iterdir()):
        run("mcopy", "-i", fat, f, "::nand/" + f.name)

    repro.normalize_fat(w / "p1.fat")
    partial = image.with_suffix(".img.partial")
    with open(partial, "wb") as out:
        out.write(prefix)
        out.write((w / "p1.fat").read_bytes())
        out.write(gap)
        with open(w / "root.sqfs", "rb") as f:
            shutil.copyfileobj(f, out)
        # Clear the beginning of any old SD overlay on a reused card.
        out.write(bytes(1024 * 1024))
    partial.chmod(0o600)
    partial.replace(image)
    print(str(image))
    print(sha(image) + "  " + image.name)

if __name__ == "__main__":
    main()
