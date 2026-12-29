# Backing up NAND over SSH

Use this procedure before installing Mujina to NAND. It reads NAND and does not
erase or write it. This procedure has not yet been tested on a miner.
Run the commands on a Linux computer in Bash. Stop if any command fails.

The backup may contain private settings or vendor firmware. Store it outside
the repository and outside the release folder, record who is responsible for
keeping it, and never distribute it. Treat vendor firmware as an opaque file:
use only byte sizes, hashes and error counters.

## 1. Prepare and check ECC

Confirm that the miner boots from microSD and that SD recovery works.
Boot the NAND-capable Mujina SD image, keep the power stable, and leave JP4 in
the SD position.

Replace the example miner address and second-disk path below. Use a private
directory on your computer:

```bash
umask 077
MINER=root@192.0.2.10
SECOND_DISK=/mnt/second-disk
R=/tmp/mujina-nand-backup
mkdir "$HOME/mujina-nand-backup" && cd "$HOME/mujina-nand-backup"
df -h .
ssh -n "$MINER" /etc/init.d/mujina-minerd stop
```

The computer needs about 600 MiB free for two backups, and the second disk
needs about 300 MiB. Keep using this same terminal for the remaining steps.
Run the installer dry run:

```bash
ssh -n "$MINER" 'mujina-install-nand --payload-dir /boot/nand --skip-backup --dry-run' | tee dry-run.txt
```

It must print **NAND ECC verified: 4-bit / 512 B**. If it does not, stop.
Do not use `--allow-weak-ecc`.

## 2. Prepare the temporary reader on the miner

NAND is larger than the miner's temporary filesystem, which is stored in RAM.
The following reader holds only 16 MiB at a time. `nanddump` skips bad
blocks by default, matching the installer. Do not use `--noecc` or `-n`.

```bash
cat > nand-reader.sh <<'READER'
#!/bin/sh
# Stream one NAND partition through temporary files; never write to NAND.
set -u
umask 077
d=/tmp/mujina-nand-backup
dev=$1
rm -f "$d/fifo" "$d/chunk" "$d/done" "$d/status" "$d/ready-"* "$d/ack-"* "$d/nanddump.log" "$d/dd.log"
mkfifo "$d/fifo" || exit 1
(
    nanddump "/dev/$dev" > "$d/fifo" 2> "$d/nanddump.log"
    echo "$?" > "$d/status"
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

ssh -n "$MINER" "umask 077; mkdir $R" &&
scp -O nand-reader.sh "$MINER:$R/nand-reader.sh"
```

Newer OpenSSH clients use SFTP for `scp` unless `-O` is given.
Dropbear does not provide an SFTP server.

## 3. Take two independent backups

Define the backup function below. It saves ECC counters and kernel logs before
and after each run, downloads every chunk with `scp -O`, and checks each
chunk's size and each partition's expected size.

```bash
ecc_state() {
    ssh -n "$MINER" 'for d in /sys/class/mtd/mtd[0-9]*; do
        m=${d##*/}
        if [ ! -r "$d/ecc_failures" ] || [ ! -r "$d/corrected_bits" ]; then
            echo "missing ECC counters for $m" >&2
            exit 1
        fi
        echo "$m $(cat "$d/ecc_failures") $(cat "$d/corrected_bits")"
    done'
}

backup_nand() (
    set -eu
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
        ssh -n "$MINER" "rm -f $R/done $R/status $R/ready-* $R/ack-* $R/data-* $R/fifo; (sh $R/nand-reader.sh $dev </dev/null >$R/reader.log 2>&1 &)"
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
    cat ecc-before.txt ecc-after.txt
    # Fail closed if any reported uncorrectable ECC count is nonzero.
    awk '$2 != 0 { bad=1 } END { exit bad }' ecc-before.txt ecc-after.txt
    if cat dmesg-before.txt dmesg-after.txt | grep -Eqi 'uncorrectable|uncorrected|ECC error|ECC.*fail'; then
        echo "Kernel log reports an ECC error" >&2
        exit 1
    fi

    sha256sum mtd*.bin > HASHES.txt
    cat HASHES.txt SIZES.txt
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
cd "$HOME/mujina-nand-backup"
(cd backup-1 && sha256sum -c SHA256SUMS) &&
(cd backup-2 && sha256sum -c SHA256SUMS) &&
diff -u backup-1/HASHES.txt backup-2/HASHES.txt &&
diff -u backup-1/SIZES.txt backup-2/SIZES.txt &&
diff -u backup-1/RESTORE-MAP.txt backup-2/RESTORE-MAP.txt &&
diff -u backup-1/proc-mtd.txt backup-2/proc-mtd.txt &&
echo "BOTH BACKUPS MATCH"
```

Continue only if this prints **BOTH BACKUPS MATCH**. Each file must also have
matched its partition size minus its bad blocks and bad-block-table blocks.

## 5. Copy to a second disk and verify

Confirm that the second path is a different, mounted disk, then copy the first
backup there:

```bash
cd "$HOME/mujina-nand-backup"
findmnt "$SECOND_DISK" &&
[ "$(stat -c %d backup-1)" != "$(stat -c %d "$SECOND_DISK")" ] &&
mkdir "$SECOND_DISK/mujina-nand-backup" &&
cp -a backup-1/. "$SECOND_DISK/mujina-nand-backup/" &&
sync &&
(cd "$SECOND_DISK/mujina-nand-backup" && sha256sum -c SHA256SUMS) &&
cmp backup-1/SHA256SUMS "$SECOND_DISK/mujina-nand-backup/SHA256SUMS" &&
echo "SECOND DISK COPY VERIFIED"
```

## 6. Clean up and proceed

After the second-disk check passes, remove only the temporary reader files:

```bash
ssh -n "$MINER" "rm -rf $R"
```

Save the dry-run output and the backup comparison results. Before erasing,
run the dry run again and confirm 4-bit ECC. Then install with:

```bash
ssh "$MINER" 'mujina-install-nand --payload-dir /boot/nand --skip-backup'
```

If a step fails or is interrupted, do not install. The temporary files are in
RAM and disappear on reboot.

## First boot from NAND

After a later installation and the first NAND boot, run:

```bash
dmesg > /tmp/first-nand-dmesg.txt
grep -i -E 'ubi|ubifs|nand|mtd|ecc|uncorrect' /tmp/first-nand-dmesg.txt
for d in /sys/class/mtd/mtd[0-9]*; do
    echo "$d failures=$(cat "$d/ecc_failures") corrected=$(cat "$d/corrected_bits")"
done
```

Save the output. The check passes only if there are no UBI or UBIFS errors,
no uncorrectable ECC reads, and all ECC failure counters are zero. If any
error appears, return to SD boot and investigate before further NAND tests.
