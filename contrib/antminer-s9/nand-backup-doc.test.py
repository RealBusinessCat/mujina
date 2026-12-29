#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
# Run the documented NAND backup and restore dry run locally with mocked devices.

import hashlib
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
# Optional arguments select another document copy and a new restore test log.
DOC = (Path(sys.argv[1]) if len(sys.argv) > 1 else REPO / "docs/nand-ssh-backup.md").read_text()

with tempfile.TemporaryDirectory(prefix="mujina-backup-doc-") as temp:
    t = Path(temp)
    for name in ("bin", "sys", "dev", "second", "parent", "boot"):
        (t / name).mkdir()
    b = t / "bin"
    backup = t / "parent/backup"
    data = t / "data"

    def mock(name, content):
        p = b / name
        p.write_text(content)
        p.chmod(0o755)

    # Support both directions and multiple files, but require scp -O.
    mock("ssh", """#!/usr/bin/env python3
import subprocess, sys
a = sys.argv[1:]
if a and a[0] == "-n":
    a = a[1:]
assert a[0] == "root@192.0.2.10", a
sys.exit(subprocess.call(["/bin/sh", "-c", " ".join(a[1:])]))
""")
    mock("scp", """#!/usr/bin/env python3
import shutil, sys
from pathlib import Path
a = sys.argv[1:]
assert a.pop(0) == "-O", "scp without -O"
def local(p):
    return p.split(":", 1)[1] if p.startswith("root@192.0.2.10:") else p
dst = Path(local(a[-1]))
for src in a[:-1]:
    p = Path(local(src))
    shutil.copyfile(p, dst / p.name if dst.is_dir() else dst)
""")
    mock("nanddump", """#!/bin/sh
cat "$1"
echo 'ECC failed: 0' >&2
""")
    mock("dmesg", "#!/bin/sh\necho 'mtd: NAND ready'\n")
    mock("findmnt", "#!/bin/sh\necho mocked second disk\n")
    mock("mount", """#!/bin/sh
set -eu
mkdir -p "$MOCK_T/data"
echo "/dev/mmcblk0p3 $MOCK_T/data ext4 rw 0 0" >> "$MOCK_T/mounts"
""")
    mock("stat", """#!/bin/sh
# Pretend the second-disk directory is a different device.
if [ "$#" -eq 3 ] && [ "$1" = -c ] && [ "$2" = %d ]; then
    if [ "$3" = "$MOCK_T/second" ]; then echo 2; else echo 1; fi
    exit 0
fi
exec /usr/bin/stat "$@"
""")
    for name in ("flash_erase", "nandwrite", "ubiattach", "ubidetach"):
        mock(name, f"""#!/bin/sh
echo "{name} $*" >> "$MOCK_T/writes.log"
exit 1
""")
    mock("mujina-install-nand", r"""#!/bin/sh
printf '%s\n' "$*" >> "$MOCK_T/installer.log"
case " $* " in
    *" --dry-run "*) ;;
    *) echo "Test refused a non-dry-run installation" >&2; exit 99 ;;
esac
if [ "$1" = --payload-dir ] && [ "$2" = /boot/nand ]; then
    shift 2
    set -- --payload-dir "$MOCK_T/boot" "$@"
fi
exec sh "$MOCK_INSTALLER" "$@"
""")

    names = ("boot", "uboot", "u-boot-env", "fpga", "kernel", "rootfs")
    mtd = "dev: size erasesize name\n" + "".join(
        f'mtd{i}: 00040000 00020000 "{name}"\n' for i, name in enumerate(names))
    (t / "mtd").write_text(mtd)
    (t / "mounts").write_text("/dev/root / squashfs ro,relatime 0 0\n/dev/mmcblk0p1 /boot vfat rw,noatime 0 0\n")
    (t / "cmdline").write_text("console=ttyPS0 root=/dev/mmcblk0p2 rootwait\n")
    (t / "compatible").write_bytes(b"bitmain,antminer-s9\0")
    marker = b"synthetic-private-dump-content"
    for i in range(len(names)):
        (t / f"dev/mtd{i}").write_bytes(marker + bytes([i + 65]) * (0x40000 - len(marker)))
        d = t / f"sys/mtd{i}"
        d.mkdir()
        for key, value in dict(bad_blocks=0, bbt_blocks=0, ecc_failures=0,
                               corrected_bits=0, ecc_strength=4, ecc_step_size=512).items():
            (d / key).write_text(f"{value}\n")
        # Linux also exposes read-only aliases, which have no ECC counters.
        (t / f"sys/mtd{i}ro").mkdir()
        (t / f"dev/mtd{i}ro").symlink_to(t / f"dev/mtd{i}")

    # Prepare a small normal installation payload for the initial dry run.
    payload = ("boot.bin", "u-boot.img", "system.bit.gz", "fit.itb", "rootfs.ubi")
    for name in payload:
        (t / "boot" / name).write_bytes(b"synthetic installation payload")
    (t / "boot/SHA256SUMS").write_text(
        subprocess.check_output(["sha256sum", *payload], cwd=t / "boot", text=True))
    cc = os.environ.get("CC", "cc")
    subprocess.run([cc, "-std=c11", "-Wall", "-Wextra", "-Werror", "-o", str(t / "keys"),
                    str(HERE / "ssh-keys/keys.c"), str(HERE / "ssh-keys/validate.c"), "-lcrypt"],
                   check=True)

    def patch(text):
        pairs = {
            "/tmp/mujina-nand-backup": str(t / "remote"),
            "/sys/class/mtd": str(t / "sys"),
            "/proc/mtd": str(t / "mtd"),
            "/proc/mounts": str(t / "mounts"),
            "/mnt/data": str(data),
            "/mnt/second-disk": str(t / "second"),
        }
        # Replace original paths in one pass so replacement paths stay unchanged.
        text = re.sub("|".join(re.escape(x) for x in pairs), lambda m: pairs[m.group(0)], text)
        return text.replace('"/dev/$dev"', '"' + str(t / "dev") + '/$dev"')

    fence = chr(96) * 3
    def blocks(text):
        return re.findall(fence + r"bash\n(.*?)\n" + fence, text, re.S)

    def section(start, end):
        a = DOC.index(start)
        return DOC[a:DOC.index(end, a + len(start))]

    first = section("## 1. Prepare", "## 4. Compare")
    initial = blocks(first)
    setup = initial[0].splitlines()
    assert setup[-1] == "ssh -n \"$MINER\" 'set -eu; /etc/init.d/mujina-minerd stop'"
    # Never stop a miner in this offline test.
    initial[0] = "\n".join(setup[:-1])
    compare = blocks(section("## 4. Compare", "## 6. Prepare"))
    restore = blocks(section("**2. Copy the backup", "**5. Restore only"))
    collect = blocks(section("## 7. Collect", "## 8. Only"))[:1]
    assert "### STOP:" in section("## 7. Collect", "## 8. Only")

    # Every documented transfer must use the legacy SCP protocol.
    for line in DOC.splitlines():
        if re.match(r"\s*scp\b", line):
            assert line.strip().startswith("scp -O"), line

    env = dict(os.environ, PATH=str(b) + ":" + os.environ["PATH"],
               MOCK_T=str(t), MOCK_INSTALLER=str(HERE / "install-nand.sh"),
               MUJINA_NAND_PROC_MTD=str(t / "mtd"),
               MUJINA_NAND_PROC_CMDLINE=str(t / "cmdline"),
               MUJINA_NAND_PROC_MOUNTS=str(t / "mounts"),
               MUJINA_NAND_DT_COMPAT=str(t / "compatible"),
               MUJINA_NAND_DEV_DIR=str(t / "dev"),
               MUJINA_NAND_SYSFS_MTD=str(t / "sys"),
               MUJINA_NAND_SYSFS_UBI=str(t / "ubi"),
               MUJINA_NAND_SHADOW=str(t / "no-shadow"),
               MUJINA_NAND_DEFAULT_HASH=str(HERE / "image/rootfs/etc/mujina-default-root-hash"),
               MUJINA_NAND_KEY_FALLBACK=str(t / "no-keys"),
               MUJINA_NAND_KEYS_TOOL=str(t / "keys"))

    # Save the documented functions for the negative checks.
    backup_setup = f'BACKUP_DIR="{backup}"'
    script = "\n".join([backup_setup] + initial + compare + restore + collect +
                       [f'declare -f > "{t}/functions.sh"'])
    result = subprocess.run(["bash", "-e", "-c", patch(script)], cwd=t, env=env,
                            text=True, capture_output=True, timeout=60)
    if result.returncode:
        raise SystemExit(result.stdout + result.stderr)

    package = (backup / "auditor-results.txt").read_text()
    assert package.splitlines().count("UNCORRECTABLE READS TOTAL: 0") == 1
    restore_log = [
        "Mocked restore dry run using a synthetic six-partition backup.",
        "",
        "===== Passing case =====",
        "mujina-install-nand --payload-dir <mock>/nand-orig --map <mock>/nand-orig/RESTORE-MAP.txt --skip-backup --dry-run",
        (backup / "restore-dry-run.txt").read_text().rstrip(),
        "",
    ]
    print((backup / "restore-dry-run.txt").read_text())
    for line in ("BOTH BACKUPS MATCH", "SECOND DISK COPY VERIFIED", "RESTORE DRY RUN PASSED",
                 "NAND ECC verified: 4-bit / 512 B"):
        assert line in package, line
    for run in ("backup-1", "backup-2"):
        for name in ("ecc-before.txt", "ecc-after.txt", "SIZES.txt", "HASHES.txt"):
            assert (backup / run / name).read_text() in package, (run, name)
        for i in range(len(names)):
            p = next((backup / run).glob(f"mtd{i}-*.bin"))
            assert p.read_bytes() == (t / f"dev/mtd{i}").read_bytes()
    assert marker.decode() not in package

    for p in [backup, *backup.rglob("*")]:
        assert p.stat().st_mode & 0o777 == (0o700 if p.is_dir() else 0o600), p

    prefix = f"""set -u
umask 077
set -o pipefail
source "{t}/functions.sh"
BACKUP_DIR="{backup}"
MINER=root@192.0.2.10
SECOND_DISK="{t}/second"
R="{t}/remote"
"""

    def run(command):
        return subprocess.run(["bash", "-c", prefix + command], cwd=t, env=env,
                              text=True, capture_output=True, timeout=30)

    def failed(command, label):
        r = run(command)
        assert r.returncode != 0, f"{label} unexpectedly succeeded\n{r.stdout}\n{r.stderr}"
        print(f"ok: {label}")
        return r

    def rejected_restore(command, label):
        r = failed(command, label)
        output = r.stdout + r.stderr
        if command == "check_restore_dry_run":
            # The documented function saves its command output to this file.
            output += (backup / "restore-dry-run.txt").read_text()
        restore_log.extend([
            "===== Rejection case: " + label + " =====",
            "exit status: " + str(r.returncode),
            output.rstrip(),
            "PASS: rejected",
            "",
        ])

    failed("collect_results", "results package does not overwrite an existing report")
    report = backup / "auditor-results.txt"
    initial_report = report.read_bytes()
    r = run("collect_results --append")
    assert r.returncode == 0, r.stdout + r.stderr
    appended = report.read_bytes()
    assert appended.startswith(initial_report)
    separator = (chr(10) + "===== Additional results collection =====" + chr(10)).encode()
    assert appended[len(initial_report):] == separator + initial_report
    assert report.stat().st_mode & 0o777 == 0o600
    failed("collect_results --unknown", "results package rejects unknown collection mode")
    assert report.read_bytes() == appended
    report.rename(backup / "saved-auditor-results.txt")
    failed("collect_results --append", "append requires an existing report")
    assert not report.exists()
    report.symlink_to(backup / "saved-auditor-results.txt")
    failed("collect_results --append", "append rejects a symbolic link")
    report.unlink()
    assert (backup / "saved-auditor-results.txt").read_bytes() == appended
    print("ok: append preserves earlier results and adds a new report")

    remote_dump = data / "nand-orig/mtd0-boot.bin"
    original = remote_dump.read_bytes()
    remote_dump.write_bytes(b"X" + original[1:])
    rejected_restore("check_restore_dry_run", "restore dry run rejects corrupted backup")
    assert "RESTORE DRY RUN PASSED" not in (backup / "restore-dry-run.txt").read_text()
    failed("collect_results", "results package rejects failed restore dry run")

    # The installer must also reject corruption independently.
    rejected_restore(f'"{b}/mujina-install-nand" --payload-dir "{data}/nand-orig" '
           f'--map "{data}/nand-orig/RESTORE-MAP.txt" --skip-backup --dry-run',
           "installer rejects corrupted restore payload")
    remote_dump.write_bytes(original)

    (t / "sys/mtd1/ecc_strength").write_text("1\n")
    rejected_restore("check_restore_dry_run", "restore dry run rejects weak ECC")
    (t / "sys/mtd1/ecc_strength").write_text("4\n")

    r = run("check_restore_dry_run")
    assert r.returncode == 0, r.stdout + r.stderr
    hashes = backup / "backup-2/HASHES.txt"
    original_hashes = hashes.read_text()
    hashes.write_text(original_hashes.replace("mtd0-", "different-", 1))
    failed("compare_backups", "comparison rejects different backup hashes")
    hashes.write_text(original_hashes)

    unset_env = dict(env)
    unset_env.pop("BACKUP_DIR", None)
    r = subprocess.run(["bash", "-e", "-c", patch(initial[0])], cwd=t, env=unset_env,
                       text=True, capture_output=True, timeout=30)
    assert r.returncode != 0 and "set BACKUP_DIR" in r.stderr, r.stdout + r.stderr
    print("ok: setup stops when BACKUP_DIR is not set")

    before = (backup / "backup-1/HASHES.txt").read_bytes()
    r = subprocess.run(["bash", "-e", "-c", backup_setup + chr(10) + patch(initial[0])], cwd=t, env=env,
                       text=True, capture_output=True, timeout=30)
    assert r.returncode != 0
    assert (backup / "backup-1/HASHES.txt").read_bytes() == before
    print("ok: existing backup is not overwritten")

    # A nonzero ECC total must be recorded and must fail collection.
    restore_r = run("check_restore_dry_run")
    assert restore_r.returncode == 0, restore_r.stdout + restore_r.stderr
    run2 = backup / "backup-2"
    ecc = run2 / "ecc-after.txt"
    manifest = run2 / "SHA256SUMS"
    old_ecc, old_manifest = ecc.read_text(), manifest.read_text()
    ecc_lines = [line.split() for line in old_ecc.splitlines()]
    ecc_lines[0][1] = "1"
    ecc_lines[1][1] = "2"
    ecc.write_text("".join(" ".join(line) + chr(10) for line in ecc_lines))
    updated = []
    for line in old_manifest.splitlines():
        if line.split()[1] == "ecc-after.txt":
            line = hashlib.sha256(ecc.read_bytes()).hexdigest() + "  ecc-after.txt"
        updated.append(line)
    manifest.write_text(chr(10).join(updated) + chr(10))
    r = failed("collect_results", "results package rejects a nonzero uncorrectable total")
    assert "UNCORRECTABLE READS TOTAL: 3" in (backup / "auditor-results.txt").read_text().splitlines()
    # An earlier zero total must not hide a later nonzero total.
    failed("collect_results --append", "appended nonzero uncorrectable total is rejected")
    (backup / "auditor-results.txt").unlink()
    ecc.write_text(old_ecc)
    manifest.write_text(old_manifest)

    # Every snippet must enable fail-closed behavior, with no disabling wrapper.
    # A private copy may have its own header that sets BACKUP_DIR.
    all_blocks = blocks(DOC[DOC.index("# Backing up NAND over SSH\n"):])
    assert all_blocks
    for block in all_blocks:
        check_block = block
        if block.startswith("# This check runs on the miner.\n"):
            check_block = block.splitlines()[1]
        assert check_block.startswith("set -eu"), block
        subprocess.run(["bash", "-n", "-c", block], check=True)
        code = "\n".join(line for line in block.splitlines() if not line.lstrip().startswith("#"))
        assert not re.search(r"\|\|\s*(true|:)(\s|;|$)", code), block
        assert not re.search(r"\bset\s+\+[a-zA-Z]*[eu]", code), block
    print("ok: every snippet enables set -eu")

    expected_ecc = "".join(f"mtd{i} 0 0\n" for i in range(len(names)))
    r = run("ecc_state")
    assert r.returncode == 0 and r.stdout == expected_ecc, r.stdout + r.stderr
    for saved in ("backup-1", "backup-2"):
        for phase in ("before", "after"):
            assert (backup / saved / f"ecc-{phase}.txt").read_text() == expected_ecc

    first_boot = blocks(DOC[DOC.index("## First boot from NAND"):])[0]
    first_boot = patch(first_boot).replace("/tmp/first-nand-dmesg.txt", str(t / "first-nand-dmesg.txt"))
    r = subprocess.run(["sh", "-c", first_boot], cwd=t, env=env,
                       text=True, capture_output=True, timeout=30)
    assert r.returncode == 0, r.stdout + r.stderr
    assert "ro failures=" not in r.stdout
    assert r.stdout.count(" failures=0 ") == len(names), r.stdout
    print("ok: ECC checks skip read-only mtd aliases")

    # A missing counter on a real partition must still stop the backup.
    counter = t / "sys/mtd2/ecc_failures"
    counter.rename(t / "saved-counter")
    r = failed("set -eu\nbackup_nand backup-missing-ecc\necho SHOULD_NOT_CONTINUE",
               "missing ECC counter on a primary partition aborts backup")
    assert "SHOULD_NOT_CONTINUE" not in r.stdout
    failed_run = backup / "backup-missing-ecc"
    assert (failed_run / "ecc-before.txt").read_text() == "mtd0 0 0\nmtd1 0 0\n"
    assert not (failed_run / "dmesg-before.txt").exists()
    assert not list(failed_run.glob("*.bin"))
    (t / "saved-counter").rename(counter)

    # Run complete documented snippets without supplying bash -e externally.
    marker_file = t / "continued"
    ssh_original = (b / "ssh").read_text()
    mock("ssh", "#!/bin/sh\nexit 42\n")
    try:
        for start, end in (("**2. Copy the backup", "**5. Restore only"),
                           ("## 8. Only", "## Restoring NAND"),
                           ("**5. Restore only", "## First boot")):
            for block in blocks(section(start, end)):
                command = prefix + patch(block) + f'\necho continued > "{marker_file}"\n'
                r = subprocess.run(["bash", "-c", command], cwd=t, env=env,
                                   text=True, capture_output=True, timeout=30)
                assert r.returncode != 0, block + "\n" + r.stdout + r.stderr
                assert not marker_file.exists(), "snippet continued after a failure:\n" + block
    finally:
        mock("ssh", ssh_original)
    print("ok: failing remote commands abort backup-related and restore snippets")

    dmesg_original = (b / "dmesg").read_text()
    mock("dmesg", "#!/bin/sh\nexit 23\n")
    try:
        r = subprocess.run(["sh", "-c", first_boot + f'\necho continued > "{marker_file}"\n'],
                           cwd=t, env=env, text=True, capture_output=True, timeout=30)
        assert r.returncode != 0 and not marker_file.exists()
    finally:
        mock("dmesg", dmesg_original)
    print("ok: first-boot check aborts when dmesg fails")

    assert not (t / "writes.log").exists(), "dry run attempted to write NAND"
    for i in range(len(names)):
        name = next((backup / "backup-1").glob(f"mtd{i}-*.bin")).name
        content = (t / f"dev/mtd{i}").read_bytes()
        assert (data / "nand-orig" / name).read_bytes() == content
    # The optional second argument saves a sanitized restore-only test log.
    if len(sys.argv) > 2:
        restore_log.append("PASS: no mock NAND erase or write operations occurred.")
        text = chr(10).join(restore_log) + chr(10)
        text = text.replace(str(t), "<mock>").replace(str(REPO), "<recipe>")
        # Omit host disk information and remove remaining host paths and MACs.
        text = "".join(line for line in text.splitlines(keepends=True)
                       if not line.startswith(("Filesystem ", "/dev/")))
        text = re.sub(r"/(?:workspace|home|tmp|var|mnt|media|Users)(?:/[^\s:;,\"'<>]*)*",
                      "<path>", text)
        text = re.sub(r"(?i)(?<![0-9a-f])(?:[0-9a-f]{2}:){5}[0-9a-f]{2}(?![0-9a-f])", "<mac>", text)
        fd = os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as out:
            out.write(text)

    print("NAND backup documentation and restore dry run: all checks passed")
