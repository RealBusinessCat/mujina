# Backing up NAND over SSH

Use this procedure before installing Mujina to NAND. It reads NAND and does not
erase or write it. This procedure has not yet been tested on a miner.
Run the commands on a Linux computer in Bash. Every snippet stops on a failing
command with `set -eu`. Run each snippet as a plain statement: do not append
`|| true`, do not use `set +e`, and do not put a snippet in an `if`, `&&` or
`||` condition, because those conditions disable `set -e`.
If a snippet fails, stop and resolve the failure before continuing.

**The original NAND dump must never be opened or inspected. Check its hashes and
sizes only.** Never display, extract, list the contents of, or directly compare
the dump files or their temporary chunks. Copying them and computing their
hashes and sizes are the only permitted operations. Never distribute the dump.

Set `BACKUP_DIR` to the absolute path of a private folder on your PC, outside
the repository and the release folder. Create this directory with mode **700**
if it is missing. Keep the directory at mode **700** and every file in it at
mode **600**. Run this procedure on the computer containing that directory.

## 1. Prepare and check ECC

Confirm that the miner boots from microSD and that SD recovery works.
Boot the NAND-capable Mujina SD image, keep the power stable, and leave JP4 in
the SD position.

First prepare a separate restore card by following step 1 of
[Restoring NAND](#restoring-nand). Boot the miner from that restore card to take
the backup, so the backup can then be copied to the same card and checked
before any NAND erase. The restore card boots the same Release 2026-12-29 system as the
release SD image.

First set `BACKUP_DIR`, for example with `BACKUP_DIR="/path/to/private/nand-backup"`. Use an absolute path.
Then replace the example miner address and second-disk path below:

```bash
set -eu -o pipefail
umask 077
MINER=root@192.0.2.10
SECOND_DISK=/mnt/second-disk
# BACKUP_DIR must already name the private backup folder.
R=/tmp/mujina-nand-backup
case "${BACKUP_DIR:-}" in
    /*) ;;
    *) echo "STOP: set BACKUP_DIR to an absolute path" >&2; exit 1 ;;
esac
if [ ! -e "$BACKUP_DIR" ] && [ ! -L "$BACKUP_DIR" ]; then
    mkdir -m 700 "$BACKUP_DIR"
fi
[ -d "$BACKUP_DIR" ]
[ ! -L "$BACKUP_DIR" ]
[ "$(stat -c %a "$BACKUP_DIR")" = 700 ]
# Never overwrite an existing backup.
existing=$(ls -A "$BACKUP_DIR")
[ -z "$existing" ]
cd "$BACKUP_DIR"
ls -ld "$BACKUP_DIR"
df -h .
# Stop the miner only after the backup folder checks pass.
ssh -n "$MINER" 'set -eu; /etc/init.d/mujina-minerd stop'
```

The parent directory must already exist. If this setup fails, stop; do not
change or overwrite an existing backup.

The computer needs about 600 MiB free for two backups, and the second disk
needs about 300 MiB. Keep using this same terminal for the remaining steps.
Run the installer dry run:

```bash
set -eu -o pipefail
cd "$BACKUP_DIR"
ssh -n "$MINER" 'set -eu; mujina-install-nand --payload-dir /boot/nand --skip-backup --dry-run' 2>&1 | tee "$BACKUP_DIR/dry-run.txt"
grep -q 'NAND ECC verified: 4-bit / 512 B' "$BACKUP_DIR/dry-run.txt"
```

It must print **NAND ECC verified: 4-bit / 512 B**. If it does not, stop.
Do not use `--allow-weak-ecc`.

## 2. Prepare the temporary reader on the miner

NAND is larger than the miner's temporary filesystem, which is stored in RAM.
The following reader holds only 16 MiB at a time. `nanddump` skips bad
blocks by default, matching the installer. Do not use `--noecc` or `-n`.

```bash
set -eu -o pipefail
cat > nand-reader.sh <<'READER'
#!/bin/sh
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
# Stream one NAND partition through temporary files; never write to NAND.
set -eu
umask 077
d=/tmp/mujina-nand-backup
dev=$1
rm -f "$d/fifo" "$d/chunk" "$d/done" "$d/status" "$d/ready-"* "$d/ack-"* "$d/nanddump.log" "$d/dd.log"
mkfifo "$d/fifo" || exit 1
(
    if nanddump "/dev/$dev" > "$d/fifo" 2> "$d/nanddump.log"; then
        echo 0 > "$d/status"
    else
        echo 1 > "$d/status"
    fi
) &
exec 3< "$d/fifo"
n=0
while :; do
    if ! dd bs=1048576 iflag=fullblock count=16 <&3 > "$d/chunk" 2> "$d/dd.log"; then
        echo "dd failed"
        exit 1
    fi
    bytes=$(wc -c < "$d/chunk")
    [ "$bytes" -gt 0 ] || break
    mv "$d/chunk" "$d/data-$n"
    echo "$bytes" > "$d/ready-$n.tmp"
    mv "$d/ready-$n.tmp" "$d/ready-$n"
    waited=0
    while [ ! -e "$d/ack-$n" ]; do
        sleep 1
        waited=$((waited + 1))
        [ "$waited" -lt 600 ] || exit 1
    done
    rm -f "$d/data-$n"
    n=$((n + 1))
done
wait
exec 3<&-
touch "$d/done"
READER

ssh -n "$MINER" "set -eu; umask 077; mkdir $R"
scp -O nand-reader.sh "$MINER:$R/nand-reader.sh"
```

Newer OpenSSH clients use SFTP for `scp` unless `-O` is given.
Dropbear does not provide an SFTP server.

## 3. Take two independent backups

Define the backup function below. It saves ECC counters and kernel logs before
and after each run, downloads every chunk with `scp -O`, and checks each
chunk's size and each partition's expected size.

```bash
set -eu -o pipefail
ecc_state() {
    ssh -n "$MINER" 'set -eu
        seen=0
        for d in /sys/class/mtd/mtd[0-9]*; do
        m=${d##*/}
        # Read-only aliases such as mtd0ro have no ECC counters.
        case "$m" in *ro) continue ;; esac
        if [ ! -r "$d/ecc_failures" ] || [ ! -r "$d/corrected_bits" ]; then
            echo "missing ECC counters for $m" >&2
            exit 1
        fi
        failures=$(cat "$d/ecc_failures")
        corrected=$(cat "$d/corrected_bits")
        echo "$m $failures $corrected"
        seen=$((seen + 1))
    done
    [ "$seen" -gt 0 ]'
}

backup_nand() (
    set -eu
    umask 077
    cd "$BACKUP_DIR"
    run=$1
    mkdir "$run"
    cd "$run"
    ssh -n "$MINER" cat /proc/mtd > proc-mtd.txt
    ecc_state > ecc-before.txt
    ssh -n "$MINER" dmesg > dmesg-before.txt
    : > RESTORE-MAP.txt
    : > SIZES.txt

    count=0
    while read -r dev size erase name; do
        case "$dev" in mtd*:) ;; *) continue ;; esac
        dev=${dev%:}
        name=$(printf '%s' "$name" | tr -d '"')
        case "$name" in ''|*[!A-Za-z0-9._-]*) echo "Unexpected partition name" >&2; exit 1 ;; esac
        file="$dev-$name.bin"
        count=$((count + 1))
        counts=$(ssh -n "$MINER" "cat /sys/class/mtd/$dev/bad_blocks /sys/class/mtd/$dev/bbt_blocks")
        set -- $counts
        [ "$#" -eq 2 ]
        expected=$((0x$size - ($1 + $2) * 0x$erase))

        # Remove markers from the previous partition before starting this one.
        ssh -n "$MINER" "set -eu; rm -f $R/done $R/status $R/ready-* $R/ack-* $R/data-* $R/fifo; (sh $R/nand-reader.sh $dev </dev/null >$R/reader.log 2>&1 &)"
        : > "$file"
        n=0
        while :; do
            waited=0
            while :; do
                state=$(ssh -n "$MINER" "if [ -f $R/ready-$n ]; then cat $R/ready-$n; elif [ -f $R/done ]; then echo done; else echo wait; fi")
                [ "$state" = wait ] || break
                waited=$((waited + 1))
                if [ "$waited" -ge 120 ]; then
                    echo "Timed out reading $dev" >&2
                    exit 1
                fi
                sleep 1
            done
            [ "$state" != done ] || break
            remote=$(ssh -n "$MINER" "sha256sum $R/data-$n")
            scp -O "$MINER:$R/data-$n" ./chunk.bin
            [ "$(wc -c < chunk.bin)" -eq "$state" ]
            [ "$(sha256sum chunk.bin | awk '{print $1}')" = "${remote%% *}" ]
            cat chunk.bin >> "$file"
            rm -f chunk.bin
            ssh -n "$MINER" "touch $R/ack-$n"
            n=$((n + 1))
        done

        ssh -n "$MINER" "cat $R/nanddump.log" > "nanddump-$dev.log"
        [ "$(ssh -n "$MINER" "cat $R/status")" = 0 ]
        actual=$(wc -c < "$file" | tr -d ' ')
        printf '%s: %s bytes, expected %s\n' "$file" "$actual" "$expected"
        [ "$actual" -eq "$expected" ]
        printf '%s %s\n' "$file" "$actual" >> SIZES.txt
        printf '%s:%s\n' "$name" "$file" >> RESTORE-MAP.txt
        if grep -Eqi 'uncorrectable|read error|I/O error|No ECC status information available' "nanddump-$dev.log"; then
            echo "Read error or missing ECC statistics in $dev" >&2
            exit 1
        fi
    done < proc-mtd.txt
    [ "$count" -gt 0 ]

    ecc_state > ecc-after.txt
    ssh -n "$MINER" dmesg > dmesg-after.txt
    echo "===== $run ECC counters before ====="
    cat ecc-before.txt
    echo "===== $run ECC counters after ====="
    cat ecc-after.txt
    # Fail closed if any reported uncorrectable ECC count is nonzero.
    awk '$2 != 0 { bad=1 } END { exit bad }' ecc-before.txt ecc-after.txt
    if cat dmesg-before.txt dmesg-after.txt | grep -Eqi 'uncorrectable|uncorrected|ECC error|ECC.*fail'; then
        echo "Kernel log reports an ECC error" >&2
        exit 1
    fi

    sha256sum mtd*.bin > HASHES.txt
    echo "===== $run sizes ====="
    cat SIZES.txt
    echo "===== $run SHA-256 hashes ====="
    cat HASHES.txt
    sha256sum mtd*.bin nanddump-*.log proc-mtd.txt RESTORE-MAP.txt SIZES.txt HASHES.txt \
        ecc-before.txt ecc-after.txt dmesg-before.txt dmesg-after.txt > SHA256SUMS
    sha256sum -c SHA256SUMS
)
backup_nand backup-1
backup_nand backup-2
```

Both runs must finish successfully. The first number beside each partition in
the ECC counter files is the uncorrectable ECC count; the second is the
corrected bit-flip count. All uncorrectable counts must be **0**.
If an ECC counter was already nonzero before the backup, stop and let the
owner decide. Never clear the kernel log to make this check pass.

## 4. Compare the two backups

```bash
set -eu -o pipefail
compare_backups() (
    set -eu
    umask 077
    cd "$BACKUP_DIR"
    (
        set -eu
        cd backup-1
        sha256sum -c SHA256SUMS
    )
    (
        set -eu
        cd backup-2
        sha256sum -c SHA256SUMS
    )
    # Compare saved metadata only; never compare or open the dump files.
    for f in HASHES.txt SIZES.txt RESTORE-MAP.txt proc-mtd.txt; do
        diff -u "backup-1/$f" "backup-2/$f"
    done
    echo "BOTH BACKUPS MATCH"
)
rm -f "$BACKUP_DIR/compare-result.txt"
compare_backups | tee "$BACKUP_DIR/compare-result.txt"
```

Continue only if this prints **BOTH BACKUPS MATCH**. Each file must also have
matched its partition size minus its bad blocks and bad-block-table blocks.

## 5. Copy to a second disk and verify

Confirm that the second path is a different, mounted disk, then copy the first
backup there. The second disk must also be kept private.

```bash
set -eu -o pipefail
copy_second_disk() (
    set -eu
    umask 077
    cd "$BACKUP_DIR"
    findmnt "$SECOND_DISK"
    [ "$(stat -c %d backup-1)" != "$(stat -c %d "$SECOND_DISK")" ]
    mkdir -m 700 "$SECOND_DISK/mujina-nand-backup"
    cp -a backup-1/. "$SECOND_DISK/mujina-nand-backup/"
    find "$SECOND_DISK/mujina-nand-backup" -type f -exec chmod 600 {} +
    sync
    (
        set -eu
        cd "$SECOND_DISK/mujina-nand-backup"
        sha256sum -c SHA256SUMS
    )
    cmp backup-1/SHA256SUMS "$SECOND_DISK/mujina-nand-backup/SHA256SUMS"
    echo "SECOND DISK COPY VERIFIED"
)
rm -f "$BACKUP_DIR/second-disk-result.txt"
copy_second_disk | tee "$BACKUP_DIR/second-disk-result.txt"
```

## 6. Prepare the restore card and run a restore dry run

Before any NAND erase, follow steps 2 to 4 of
[Restoring NAND](#restoring-nand). Those steps copy the backup to the restore
card, check its hashes and sizes, and run the restore installer with
`--dry-run`. Do **not** run the actual restore.

## 7. Collect results and STOP for Auditor

```bash
set -eu -o pipefail
collect_results() (
    set -eu
    umask 077
    cd "$BACKUP_DIR"
    mode=new
    if [ "$#" -eq 1 ] && [ "$1" = --append ]; then
        mode=append
        if [ ! -f auditor-results.txt ] || [ -L auditor-results.txt ]; then
            echo "STOP: append requires an existing regular auditor-results.txt." >&2
            exit 1
        fi
    elif [ "$#" -ne 0 ]; then
        echo "Usage: collect_results [--append]" >&2
        exit 1
    elif [ -e auditor-results.txt ] || [ -L auditor-results.txt ]; then
        echo "STOP: auditor-results.txt already exists; run collect_results --append to add a report." >&2
        exit 1
    fi
    grep -q 'NAND ECC verified: 4-bit / 512 B' dry-run.txt
    grep -qx 'BOTH BACKUPS MATCH' compare-result.txt
    grep -qx 'SECOND DISK COPY VERIFIED' second-disk-result.txt
    grep -qx 'RESTORE DRY RUN PASSED' restore-dry-run.txt

    diff -u backup-1/HASHES.txt backup-2/HASHES.txt
    diff -u backup-1/SIZES.txt backup-2/SIZES.txt
    for run in backup-1 backup-2; do
        (
            set -eu
            cd "$run"
            sha256sum -c --status SHA256SUMS
        )
        for f in ecc-before.txt ecc-after.txt SIZES.txt HASHES.txt; do
            [ -s "$run/$f" ]
        done
        awk 'NF != 3 || $2 !~ /^[0-9]+$/ { bad=1 } END { exit bad }' "$run/ecc-before.txt" "$run/ecc-after.txt"
        if cat "$run/dmesg-before.txt" "$run/dmesg-after.txt" |
            grep -Eqi 'uncorrectable|uncorrected|ECC error|ECC.*fail'; then
            echo "Kernel log reports an ECC error in $run" >&2
            exit 1
        fi
    done

    # Sum uncorrectable counters recorded before and after both backup runs.
    uncorrectable=$(cat backup-1/ecc-before.txt backup-1/ecc-after.txt \
        backup-2/ecc-before.txt backup-2/ecc-after.txt |
        awk '{ total += $2 } END { printf "%.0f", total }')

    find "$BACKUP_DIR" -type d -exec chmod 700 {} +
    find "$BACKUP_DIR" -type f -exec chmod 600 {} +

    # Only verification metadata goes into this package; no dump is included.
    write_results() {
            echo "===== Initial installer dry run ====="
            cat dry-run.txt
            for run in backup-1 backup-2; do
                echo "===== $run ECC counters before ====="
                cat "$run/ecc-before.txt"
                echo "===== $run ECC counters after ====="
                cat "$run/ecc-after.txt"
                echo "===== $run sizes ====="
                cat "$run/SIZES.txt"
                echo "===== $run SHA-256 hashes ====="
                cat "$run/HASHES.txt"
            done
            echo "===== Comparison ====="
            grep -x 'BOTH BACKUPS MATCH' compare-result.txt
            echo "===== Second disk ====="
            grep -x 'SECOND DISK COPY VERIFIED' second-disk-result.txt
            echo "===== Restore dry run ====="
            cat restore-dry-run.txt
            echo "===== Uncorrectable reads ====="
            echo "UNCORRECTABLE READS TOTAL: $uncorrectable"
    }
    set -C
    if [ "$mode" = append ]; then
        {
            echo
            echo "===== Additional results collection ====="
            write_results
        } >> auditor-results.txt
    else
        write_results > auditor-results.txt
    fi
    chmod 600 auditor-results.txt
    cat auditor-results.txt
    last_total=$(tail -n 1 auditor-results.txt)
    if [ "$last_total" != 'UNCORRECTABLE READS TOTAL: 0' ]; then
        echo "STOP: uncorrectable reads were recorded; do not install." >&2
        exit 1
    fi
    echo "STOP: send $BACKUP_DIR/auditor-results.txt to Auditor and wait for check-off."
)
collect_results
```

`UNCORRECTABLE READS TOTAL: N` is the sum of the uncorrectable ECC counters
saved before and after both backup runs. It must be
`UNCORRECTABLE READS TOTAL: 0`. If it is not zero, collection fails; do not install.

To collect another report without replacing earlier ones, run the following in
the same Bash terminal after defining `collect_results` above. The new report is
appended to `auditor-results.txt`. Send the whole file to Auditor. Running
`collect_results` without an argument never overwrites an existing report.

```bash
set -eu -o pipefail
collect_results --append
```

Send only `auditor-results.txt` from `BACKUP_DIR`
to Auditor. Do not send the NAND dump files.

### STOP: do not enter YES or ERASE

**STOP HERE. Wait until Auditor explicitly checks off this results package.**
Do not start the NAND installer without `--dry-run`, and do not enter **YES**
or **ERASE**, before that check-off. If any result is missing, differs, or
reports an error, stop and do not install. A new backup or any change to the
backup or the planned installation requires a new results package and a new
check-off.

## 8. Only after Auditor's check-off

After Auditor has approved the results, remove only the temporary reader files:

```bash
set -eu -o pipefail
ssh -n "$MINER" "set -eu; rm -rf $R"
```

Run the dry run again immediately before installing and confirm 4-bit ECC:

```bash
set -eu -o pipefail
ssh -n "$MINER" 'set -eu; mujina-install-nand --payload-dir /boot/nand --skip-backup --dry-run'
```

Only if that passes, **and** Auditor has checked off the results, run:

```bash
set -eu -o pipefail
ssh "$MINER" 'set -eu; mujina-install-nand --payload-dir /boot/nand --skip-backup'
```

With `--skip-backup`, the installer asks for **YES** and then starts erasing.
Do not start this command before Auditor's check-off. Keep both the second-disk
backup and the restore card.

If a step fails or is interrupted, do not install. The temporary reader files
are in RAM and disappear on reboot.

## Restoring NAND

The private restore-card image is `mujina-s9-release-20261229-restore.img`, supplied
beside `mujina-s9-release-20261229.img`. It contains the same Release 2026-12-29 boot files and root
filesystem, plus an empty 320 MiB ext4 third partition. Restoration has been tested with local mocks, not on a miner.

Use `scp -O` for every file transfer. **The original NAND dump must never be
opened or inspected. Check its hashes and sizes only.**

**1. Write a separate restore card before taking the backup.**

On the computer, in the folder containing the Release 2026-12-29 images, verify the image:

```bash
set -eu -o pipefail
grep ' mujina-s9-release-20261229-restore.img$' SHA256SUMS | sha256sum -c -
```

Write `mujina-s9-release-20261229-restore.img` to a separate microSD card of at least
1 GB using the normal image-writing procedure. Writing replaces everything on
the selected card. The card becomes a private copy as soon as a backup is
stored on it. Boot the miner from this card with JP4 in the SD position to take
the backup.

**2. Copy the backup to the restore card.**

The third partition, `/dev/mmcblk0p3`, is not mounted automatically.

```bash
set -eu -o pipefail
mount_restore_partition() {
    ssh -n "$MINER" 'set -eu
        umask 077
        mkdir -p /mnt/data
        if ! grep -Eq "^/dev/mmcblk0p3 /mnt/data ext4 " /proc/mounts; then
            mount -t ext4 /dev/mmcblk0p3 /mnt/data
        fi
        grep -Eq "^/dev/mmcblk0p3 /mnt/data ext4 " /proc/mounts
        chmod 700 /mnt/data
        df -k /mnt/data'
}

copy_to_restore_card() (
    set -eu
    umask 077
    cd "$BACKUP_DIR/backup-1"
    sha256sum -c SHA256SUMS
    ssh -n "$MINER" cat /proc/mtd | diff -u proc-mtd.txt -
    mount_restore_partition
    ssh -n "$MINER" 'set -eu; umask 077; mkdir /mnt/data/nand-orig; chmod 700 /mnt/data/nand-orig'
    scp -O proc-mtd.txt RESTORE-MAP.txt SHA256SUMS SIZES.txt HASHES.txt \
        ecc-before.txt ecc-after.txt dmesg-before.txt dmesg-after.txt \
        nanddump-*.log mtd*.bin "$MINER:/mnt/data/nand-orig/"
    ssh -n "$MINER" 'set -eu; chmod 600 /mnt/data/nand-orig/*; sync'
)
copy_to_restore_card
```

If the transfer fails, stop. If `/mnt/data/nand-orig` already exists, the copy
command stops rather than overwriting it. An already completed copy can still
be checked with steps 3 and 4.

**3. Check the copied files by hashes and sizes only.**

```bash
set -eu -o pipefail
verify_restore_card() (
    set -eu
    cd "$BACKUP_DIR/backup-1"
    mount_restore_partition
    ssh -n "$MINER" cat /proc/mtd | diff -u proc-mtd.txt -
    ssh -n "$MINER" sha256sum /mnt/data/nand-orig/SHA256SUMS |
        awk '{print $1}' > "$BACKUP_DIR/restore-manifest-check.txt"
    remote_manifest=$(cat "$BACKUP_DIR/restore-manifest-check.txt")
    local_manifest=$(sha256sum SHA256SUMS | awk '{print $1}')
    [ "$remote_manifest" = "$local_manifest" ]
    ssh -n "$MINER" 'set -eu
        cd /mnt/data/nand-orig
        sha256sum -c SHA256SUMS
        while read -r file size; do
            [ "$(wc -c < "$file")" -eq "$size" ] || exit 1
        done < SIZES.txt'
    echo "RESTORE CARD COPY VERIFIED"
)
verify_restore_card
```

**4. Run the restore dry run.**

```bash
set -eu -o pipefail
restore_dry_run() (
    set -eu
    umask 077
    cd "$BACKUP_DIR"
    verify_restore_card
    ssh -n "$MINER" 'set -eu; mujina-install-nand --payload-dir /mnt/data/nand-orig --map /mnt/data/nand-orig/RESTORE-MAP.txt --skip-backup --dry-run' 2>&1
    echo "RESTORE DRY RUN COMPLETED"
)
check_restore_dry_run() (
    set -eu
    umask 077
    rm -f "$BACKUP_DIR/restore-dry-run.txt"
    restore_dry_run > "$BACKUP_DIR/restore-dry-run.txt"
    cat "$BACKUP_DIR/restore-dry-run.txt"
    grep -q 'All payload SHA-256 checksums verified\.$' "$BACKUP_DIR/restore-dry-run.txt"
    grep -q 'NAND ECC verified: 4-bit / 512 B' "$BACKUP_DIR/restore-dry-run.txt"
    grep -q 'DRY RUN: no backups were written and no NAND blocks were erased or flashed\.$' "$BACKUP_DIR/restore-dry-run.txt"
    # The installer must have planned every partition recorded in the backup.
    while IFS=: read -r name file; do
        grep -qF -- "$file" "$BACKUP_DIR/restore-dry-run.txt"
    done < "$BACKUP_DIR/backup-1/RESTORE-MAP.txt"
    echo "RESTORE DRY RUN PASSED" >> "$BACKUP_DIR/restore-dry-run.txt"
    echo "RESTORE DRY RUN PASSED"
)
check_restore_dry_run
```

The output is saved in `restore-dry-run.txt` and ends with
**RESTORE DRY RUN PASSED**. A restore dry run does not erase or write NAND.
Return to step 7 to collect the results for Auditor.

**5. Restore only if recovery is needed later.**

**STOP: restoring also erases and rewrites NAND. Do not proceed without
Auditor's check-off for that restore.**

Power off and boot the saved restore card with JP4 in the SD position. Keep
the power stable. Set `MINER` to the miner's address, then mount the saved
partition and repeat the dry run:

```bash
set -eu -o pipefail
ssh -n "$MINER" 'set -eu
    /etc/init.d/mujina-minerd stop
    mkdir -p /mnt/data
    if ! grep -Eq "^/dev/mmcblk0p3 /mnt/data ext4 " /proc/mounts; then
        mount -t ext4 /dev/mmcblk0p3 /mnt/data
    fi
    grep -Eq "^/dev/mmcblk0p3 /mnt/data ext4 " /proc/mounts
    cd /mnt/data/nand-orig
    sha256sum -c SHA256SUMS
    mujina-install-nand --payload-dir /mnt/data/nand-orig --map /mnt/data/nand-orig/RESTORE-MAP.txt --skip-backup --dry-run'
```

The command `sha256sum -c` checks the copied files against their saved checksums.
Confirm that the dry run prints
`All payload SHA-256 checksums verified.`,
`NAND ECC verified: 4-bit / 512 B` and the `DRY RUN:` line.

Only after those checks pass and Auditor approves the restore, run:

```bash
set -eu -o pipefail
ssh "$MINER" 'set -eu; mujina-install-nand --payload-dir /mnt/data/nand-orig --map /mnt/data/nand-orig/RESTORE-MAP.txt --skip-backup'
```

If the installer finishes successfully, power off, move **JP4** to NAND, remove
the microSD card, and power on. If it fails, keep booting from SD.

If the restore card must be recreated, write a new one as in step 1 and boot
it. The second-disk copy can then be sent directly to the miner:

```bash
set -eu -o pipefail
SECOND_DISK=/mnt/second-disk
(
    set -eu
    cd "$SECOND_DISK/mujina-nand-backup"
    sha256sum -c SHA256SUMS
    ssh -n "$MINER" 'set -eu
        umask 077
        mkdir -p /mnt/data
        if ! grep -Eq "^/dev/mmcblk0p3 /mnt/data ext4 " /proc/mounts; then
            mount -t ext4 /dev/mmcblk0p3 /mnt/data
        fi
        grep -Eq "^/dev/mmcblk0p3 /mnt/data ext4 " /proc/mounts
        chmod 700 /mnt/data
        mkdir /mnt/data/nand-orig'
    scp -O proc-mtd.txt RESTORE-MAP.txt SHA256SUMS SIZES.txt HASHES.txt \
        ecc-before.txt ecc-after.txt dmesg-before.txt dmesg-after.txt \
        nanddump-*.log mtd*.bin "$MINER:/mnt/data/nand-orig/"
    ssh -n "$MINER" 'set -eu
        chmod 600 /mnt/data/nand-orig/*
        sync
        cd /mnt/data/nand-orig
        sha256sum -c SHA256SUMS'
)
```

Then repeat step 5.

## First boot from NAND

After a later installation and the first NAND boot, run:

```bash
# This check runs on the miner.
set -eu
dmesg > /tmp/first-nand-dmesg.txt
grep -i -E 'ubi|ubifs|nand|mtd|ecc|uncorrect' /tmp/first-nand-dmesg.txt
seen=0
for d in /sys/class/mtd/mtd[0-9]*; do
    case "${d##*/}" in *ro) continue ;; esac
    failures=$(cat "$d/ecc_failures")
    corrected=$(cat "$d/corrected_bits")
    echo "$d failures=$failures corrected=$corrected"
    [ "$failures" -eq 0 ]
    seen=$((seen + 1))
done
[ "$seen" -gt 0 ]
```

Save the output. The check passes only if there are no UBI or UBIFS errors,
no uncorrectable ECC reads, and all ECC failure counters are zero. If any
error appears, return to SD boot and investigate before further NAND tests.
