# Antminer S9 (experimental)

## Security

**SECURITY WARNING: By default this image accepts logins as root with the password "root" on the console and over SSH, and its web UI and API listen on your whole local network (port 80) with no login. Anyone who can reach this miner on your network can take full control of it, change its pool and payout settings, and change voltage, frequency and fan settings, which can damage the hardware. Use it only on a network you trust, never expose it to the internet, change the root password right away with `passwd`, and see [Make the web UI local-only](#make-the-web-ui-local-only) to make the web UI and API local-only. Provided under GPL-3.0-or-later with NO WARRANTY.**

### Change the root password

Log in on the serial console or with `ssh root@<miner-ip>`, run `passwd`,
and enter the new password twice.

### Make the web UI local-only

The image listens on all network interfaces, `MUJINA_API_LISTEN=0.0.0.0:80`,
by default. To keep the web UI and API on the miner only, edit
`/boot/mujina.env` on the miner and add the following line, replacing any
existing `MUJINA_API_LISTEN` line:

```sh
MUJINA_API_LISTEN=127.0.0.1:80
```

Restart the miner service to apply the change:

```sh
/etc/init.d/mujina-minerd restart
```

You can also add the same line to `mujina.env` on the SD card's FAT boot
partition from a computer before booting. To open the web UI to the network
again, set `MUJINA_API_LISTEN=0.0.0.0:80` or remove that line, then restart
the service.

Mujina can drive all three hashboards (189 BM1387 chips) of an Antminer
S9 from the S9's own control board (Xilinx Zynq-7010, 32-bit ARMv7). On
one test S9i at 450 / 375 / 450 MHz and 8.20 V, a 23 h 58 m soak
averaged 9.149 TH/s and 694.1 W at the wall (75.9 J/TH), with 0
duplicates, 0 hardware errors, 0 pool rejects and no restarts. That
soak ran a fixed-settings build from microSD with a Stratum V1 pool;
the autotuner, Stratum V2, the fallback pool, the web UI and NAND boot
were not part of it. See
[antminer-s9-results.md](antminer-s9-results.md) for the measurements
and [antminer-s9-overview.md](antminer-s9-overview.md) for a plain
overview of what the port does and what is still missing.

With `MUJINA_S9_ENABLE=1` and a pool configured, the daemon finds the
plugged hashboards, brings them up at conservative settings (8.60 V,
250 MHz), controls the fans from the board temperatures, and hashes the
pool's jobs. Every nonce is checked in software before it is reported as
a share. Without a pool URL and worker the daemon stays idle in the
"Awaiting pool setup" state with the hashboards off, and serves the web
UI so a pool can be entered there.

> **Read this first.** This S9 port is experimental and unofficial (see
> the fork notice in the [README](../README.md)). You use it at your own
> risk.
>
> - **No warranty.** Mujina is free software under GPL-3.0-or-later and
>   comes with NO WARRANTY, to the extent permitted by law (sections 15
>   and 16 of [LICENSE](../LICENSE)). The authors are not liable for
>   damage to your miner or property, or for lost mining income.
> - **It can damage hardware.** Wrong voltage, frequency, fan or
>   temperature settings can permanently damage hashboards, the power
>   supply or the control board. The protections under
>   [Safety behavior](#safety-behavior) are software and can fail.
>   Raising frequency or voltage above the defaults is overclocking; do
>   it at your own risk.
> - **Electrical and fire hazard.** An S9 draws hundreds of watts and
>   can exceed a kilowatt. Use a correctly rated circuit, outlet and
>   power supply, keep cables in good condition and the miner away from
>   anything flammable, and do not leave it unattended until you trust
>   your setup. Disconnect power before touching hashboards, cables or
>   the PSU.
> - **Warranty.** Installing third-party firmware may void any
>   manufacturer or seller warranty.
> - **NAND writes can make the control board unbootable.** Read the
>   warning under
>   [Permanent NAND installation](#permanent-nand-installation) first.
> - **No login on the web UI or API.** Anyone who can reach the port can
>   change your pool or reboot the miner; see
>   [Web UI and live data feeds](#web-ui-and-live-data-feeds).
> - **Default password.** See [Security](#security) for the security warning.
>   You can also copy your public key to `authorized_keys` on the SD boot
>   partition before or after first boot; see [BUILD.md](../BUILD.md#first-access).
>   The miner merges new SD keys on every boot and keeps existing keys.
>   To remove a key, edit the miner's `/etc/dropbear/authorized_keys`, not the
>   SD file; remove it from SD too if it is still there, or the next boot adds it again.
> - **Not affiliated.** Antminer and Bitmain are names of Bitmain
>   Technologies; Braiins and Braiins OS are names of Braiins Systems.
>   They are used only to identify compatible hardware and software.
>   This port is not affiliated with or endorsed by Bitmain, Braiins or
>   the 256 Foundation.

## Contents

- [Requirements](#requirements)
- [Quick test from /tmp
  (non-destructive)](#quick-test-from-tmp-non-destructive)
- [Persistent install](#persistent-install)
- [SD card MAC address](#sd-card-mac-address)
- [Permanent NAND installation](#permanent-nand-installation)
- [Configuration reference](#configuration-reference)
- [Pools: fallback and Stratum V2](#pools-fallback-and-stratum-v2)
- [Two-stage autotuner](#two-stage-autotuner)
- [Safety behavior](#safety-behavior)
- [Building from source](#building-from-source)
- [Bring-up sequence](#bring-up-sequence)
- [Hardware interfaces](#hardware-interfaces)
- [Tuning takeaways](#tuning-takeaways)
- [Web UI and live data feeds](#web-ui-and-live-data-feeds)
- [Troubleshooting](#troubleshooting)

## Requirements

- An Antminer S9 (batch 6+), S9i, or S9j Zynq-7010 control board and
  63-chip BM1387 hashboards (see
  [SUPPORTED_HARDWARE.md](../SUPPORTED_HARDWARE.md) for the full
  compatibility matrix and unsupported variants).
- A Linux image on the control board that loads an s9io FPGA bitstream
  and exposes its register windows as UIO devices named
  `chainN-common`, `chainN-cmd-rx`, `chainN-work-rx`, `chainN-work-tx`
  and `fan-control`, plus `/dev/i2c-0` and the sysfs GPIO interface.
  Braiins OS (OpenWrt based) provides all of these. Standalone SD
  images also need the FPGA clocks set correctly; see
  [Hardware interfaces](#hardware-interfaces).
  Check UIO exposure with:

  ```sh
  ls /sys/class/uio/
  grep -H . /sys/class/uio/uio*/name
  ```

- An SD card image or installed system that meets the points above.
  This project's own SD image is not published: no SD card image from
  this project is offered for download. The scripts that build the
  microSD image are in
  [`contrib/antminer-s9/image/`](../contrib/antminer-s9/image/README.md).
  See [BUILD.md](../BUILD.md) for packaging a complete image with the FPGA
  bitstream and NAND installation payloads.
  An image built from that recipe has
  not been booted on a miner. The persistent install below puts Mujina
  on a running Braiins OS instead.
- Root access over SSH, and a way to copy files to the miner (`scp`).
- A static ARMv7 musl build of `mujina-minerd` (see
  [Building from source](#building-from-source)). Being static, it runs
  without installing libraries on the miner.

Stop any other miner process that uses the FPGA, the fans, or the PICs
before starting Mujina, and stay with the machine during first power-up.

## Quick test from /tmp (non-destructive)

`/tmp` is a RAM disk: nothing installed this way survives a reboot, and
the existing miner stays installed.

1. Copy the binary to the miner:

   ```sh
   scp -O mujina-minerd root@<miner>:/tmp/
   ssh root@<miner>
   chmod +x /tmp/mujina-minerd
   ```

2. Stop the running miner so it does not fight over the FPGA, fans and
   voltage controllers:

   ```sh
   /etc/init.d/bosminer stop      # Braiins OS
   ```

3. Start Mujina with your pool. The hashboards are only powered when a
   pool URL and worker are set; without them the daemon logs
   `Awaiting pool setup` and stays idle with the boards off:

   ```sh
   cd /tmp
   MUJINA_S9_ENABLE=1 MUJINA_USB_DISABLE=1 RUST_LOG=info \
     MUJINA_POOL_URL=stratum+tcp://pool.example.com:3333 \
     MUJINA_POOL_USER=<worker> MUJINA_POOL_PASS=x ./mujina-minerd
   ```

   Within a few seconds the log should show, for each plugged board:

   - `Hashboard present.`
   - `Chip addresses assigned and verified.` with `chips=63`
   - `Chip PLLs set.` with `mhz=250.00`
   - `All chips answer at the new baud rate; ticket mask set.`
   - `Temperature sensor found.`
   - `Hashing started.`
   - every 30 s, `Chain status.` with `hashrate`, `valid_nonces`,
     `hw_errors`, `duplicates` and the temperatures
   - every 10 s, `Board status.` with fan RPM, PWM, `hottest_c` and
     `ths`

4. In a second SSH session, check the API of the manually started daemon
   above (that command uses `127.0.0.1:7785`; see
   [Web UI and live data feeds](#web-ui-and-live-data-feeds) for the image service):

   ```sh
   curl -s http://127.0.0.1:7785/api/v0/health
   curl -s http://127.0.0.1:7785/api/v0/miner
   ```

5. Stop it with Ctrl-C (or `kill -TERM <pid>`). The log ends with
   `Antminer S9 shut down: hashboards off, fans at fail-safe speed.`

6. Go back to the previous miner: stop Mujina, then

   ```sh
   /etc/init.d/bosminer start
   ```

   or simply reboot.

## Persistent install

Example files are in [`contrib/antminer-s9/`](../contrib/antminer-s9/):
an OpenWrt/BusyBox init script and an environment file.

```sh
scp -O mujina-minerd root@<miner>:/usr/local/bin/mujina-minerd
scp -O contrib/antminer-s9/mujina-minerd.init root@<miner>:/etc/init.d/mujina-minerd
scp -O contrib/antminer-s9/mujina-minerd.env.example root@<miner>:/etc/mujina-minerd.env
ssh root@<miner>
chmod 755 /usr/local/bin/mujina-minerd /etc/init.d/mujina-minerd
chmod 600 /etc/mujina-minerd.env
vi /etc/mujina-minerd.env        # pool URL and worker, optional tuning

/etc/init.d/bosminer stop
/etc/init.d/bosminer disable     # so it does not start again at boot
/etc/init.d/mujina-minerd start
logread -f | grep mujina
```

To start at boot: `/etc/init.d/mujina-minerd enable`.

Web UI changes to the pool settings land in
`/etc/mujina-minerd.env`, the same file this init script reads, so they
are kept across restarts. This works because the init script reads
`/etc/mujina-minerd.env` and, unless that file sets
`MUJINA_CONFIG_PATH` itself, tells the daemon to save there too. That
also covers env files written before this default existed. Without the
init script, the daemon would save to `MUJINA_CONFIG_PATH`, which
defaults to `/boot/mujina.env` (the BOOT partition of the Mujina SD
image). The example file therefore leaves the line commented out.

Upgrading an existing install: do not copy the example over your
current `/etc/mujina-minerd.env`, because that would wipe its pool,
tuning and fan settings. Edit your current file instead. Also copy the
new `contrib/antminer-s9/mujina-minerd.init` to
`/etc/init.d/mujina-minerd`. The new init script is what points the
daemon at `/etc/mujina-minerd.env`. With the old init script and no
`MUJINA_CONFIG_PATH` line, web UI changes still go to
`/boot/mujina.env` and are lost on restart. Then restart the service.
The records file, `mujina-records.json`, is kept next to the settings
file the web UI writes.

On the Mujina SD image the settings file is `/boot/mujina.env`. Leave
`MUJINA_CONFIG_PATH` unset there too, so web UI changes stay in that
file.

`stop` and `restart` send SIGTERM and wait up to 20 s, so the daemon
turns the hashboards off and leaves the fans at full speed before it
exits. The init script does not stop `bosminer` by itself; set
`MUJINA_STOP_BOSMINER=1` in the environment file to have `start` stop
it.

To go back to Braiins OS mining:

```sh
/etc/init.d/mujina-minerd stop
/etc/init.d/mujina-minerd disable
/etc/init.d/bosminer enable
/etc/init.d/bosminer start
```

## SD card MAC address

An unofficial Mujina S9 port SD image contains no MAC address. On the
first boot from a card, the miner generates a random locally
administered unicast address (`02:xx:xx:xx:xx:xx`) and saves it as
`mac-address.txt` on the card's BOOT partition (the FAT partition that
also holds `mujina.env`). Every later boot reads that file and uses the
same address, so the miner keeps the same DHCP lease. Lines starting
with `#` are comments; the address itself is written in lowercase
`xx:xx:xx:xx:xx:xx` form.

Because the address lives on the card, flashing a new image onto the card
erases it, and the miner picks a new random address on its next boot. If
you reserved an IP address for the miner in your router, or simply want
it to keep its current address, copy the MAC before re-flashing and write
it back afterwards with
[`contrib/antminer-s9/pin-mac.sh`](../contrib/antminer-s9/pin-mac.sh).

Keep the MAC across a re-flash:

1. Mount the old card's BOOT partition (for example at `/mnt/sd-boot`)
   and save its MAC:

   ```sh
   contrib/antminer-s9/pin-mac.sh --save-mac s9-mac.txt --from-boot /mnt/sd-boot
   ```

2. Flash the new image, then mount the new card's BOOT partition.

3. Write the saved MAC back (`--mac-file` is an alias for
   `--preserve-mac`):

   ```sh
   contrib/antminer-s9/pin-mac.sh --boot-dir /mnt/sd-boot --preserve-mac s9-mac.txt
   ```

   If both cards (or card readers) are mounted at the same time, one
   command copies the MAC from the old card to the new one:

   ```sh
   contrib/antminer-s9/pin-mac.sh --from-boot /mnt/old-boot --boot-dir /mnt/new-boot
   ```

To pin a specific address instead:

```sh
contrib/antminer-s9/pin-mac.sh --boot-dir /mnt/sd-boot --mac 02:00:00:00:00:01
```

`pin-mac.sh --check <addr>` validates an address without writing
anything. The tool accepts six hex octets separated by `:` or `-`, in
upper or lower case, and writes the lowercase `:` form, using the same
file layout the miner creates on first boot. It writes the file
atomically (temporary file, then rename) with mode `0644`, and refuses
to read or replace a symlink. It rejects:

- malformed addresses, including extra spaces, mixed separators and
  anything other than hex digits and separators;
- the all-zeros address `00:00:00:00:00:00`;
- the broadcast address `ff:ff:ff:ff:ff:ff`;
- multicast addresses (an odd first octet, such as `01:...` or
  `03:...`).

A valid address whose first octet has the locally administered bit clear
(for example `00:11:22:33:44:55`) is accepted with a warning. For a
custom address, prefer a locally administered one starting with `02`,
`06`, `0a` or `0e`. Keeping a miner's existing hardware address is
fine even if it is globally administered.

Never give two miners on the same network the same MAC address. Switches
and routers expect each MAC to identify one device, so duplicates cause
dropped or misdirected traffic, flapping connections and unstable DHCP
leases on both miners. Only copy a MAC back onto a card for the same
miner, and never reuse a saved MAC file for a different miner.

## Permanent NAND installation

Once you have verified Mujina from a microSD card, you can install it
permanently onto the Antminer S9's onboard 256 MiB NAND flash with
[`contrib/antminer-s9/install-nand.sh`](../contrib/antminer-s9/install-nand.sh)
so the miner boots Mujina without a microSD card inserted.

> **Warning: this step can leave the control board unable to boot from
> NAND.** `install-nand.sh` erases and rewrites the onboard NAND.
> Earlier versions were run three times on one live S9i on 2026-12-22,
> each time with `--skip-backup`, relying on one backup of the original
> Braiins flash taken beforehand. The first run, with an earlier version
> of the installer, hit an erase I/O error on one partition and reported
> large ECC-failed counts, yet still reported OK. The third run was
> clean, and the miner then booted and mined from NAND for 57 minutes.
> All three runs used versions of the installer older than the one in
> this repository. The current version adds stricter erase and ECC
> checks, a full backup and a second confirmation, and has been tested
> with mocks only, not on a miner. A cold power-cycle boot from NAND is
> unproven. There is no automatic rollback. The built-in backup and the
> restore have only been tested with mocks. On this image the SD card
> cannot hold the built-in backup, so this guide backs up over SSH
> instead (see the steps below). That SSH backup has not been tried on a
> miner. Our backup of the original Braiins flash was read by a kernel set to
> 1-bit ECC instead of the chip's 4-bit on-die ECC, which probably explains
> why it reports many uncorrectable reads, and it may not restore exactly.
> The steps below check the ECC mode before the backup. The installer backs
> up every partition listed in `/proc/mtd`, including `u-boot-env`. A power cut,
> a bad payload or a bug during the write can leave NAND unbootable.
> Booting from microSD (JP4 in the SD position) does not depend on NAND
> and is the recovery path. Continue only if you accept the risk of
> losing the stock firmware.

### Prerequisites

- **Boot from microSD** with jumper **JP4** (next to the microSD slot)
  in the SD position. `install-nand.sh` refuses to run if the miner is
  booted from NAND.
- **NAND-enabled kernel & `mtd-utils`**: the SD-only test image
  disables the NAND controller (`&nfc0 { status = "disabled"; }`) so
  testing never touches NAND. Before flashing NAND, boot an SD image
  built with `&nfc0 { status = "okay"; }` in the device tree and
  `mtd-utils` (`flash_erase`, `nandwrite`, `nanddump`) installed,
  and verify `cat /proc/mtd` lists your board's partitions.
- **Stage payloads and `SHA256SUMS`**: place the NAND payload files
  (`boot.bin`, `u-boot.img`, `system.bit.gz`, `fit.itb`,
  `rootfs.ubi`, or your custom set) and their `SHA256SUMS` manifest
  in `/boot/nand` (or pass `--payload-dir <dir>`). These payload files
  are not included in this repository and are not offered for
  download. The U-Boot notes in
  [`contrib/antminer-s9/u-boot/`](../contrib/antminer-s9/u-boot/README.md)
  build only `boot.bin` and `u-boot.img`. The SD image recipe in
  [`contrib/antminer-s9/image/`](../contrib/antminer-s9/image/README.md)
  builds `fit.itb` and the root filesystem of the SD card image. It
  does not include the FPGA bitstream `system.bit.gz`, which the image
  needs before the miner program can start. It does not build the
  NAND payloads.

### Steps

1. Copy `install-nand.sh` to the miner (or bundle it into the SD image
   rootfs as `/usr/sbin/mujina-install-nand`):

   ```sh
   scp -O contrib/antminer-s9/install-nand.sh root@<miner>:/usr/sbin/mujina-install-nand
   ssh root@<miner>
   chmod 755 /usr/sbin/mujina-install-nand
   ```

   Run the dry run without the built-in backup now. It only reads, and
   it confirms that the kernel uses the NAND's 4-bit ECC, which the
   backup in step 2 depends on. It needs the payloads and their
   `SHA256SUMS` in `/boot/nand` (see Prerequisites):

   ```sh
   mujina-install-nand --payload-dir /boot/nand --skip-backup --dry-run
   ```

   It must print `NAND ECC verified: 4-bit / 512 B`. If it stops with
   an ECC error, or finishes without printing that line, do not take
   the backup. That kernel would read NAND with the wrong ECC and could
   silently change bits in the dumps.

2. Back up NAND to your computer over SSH. Use the step-by-step
   [SSH NAND backup procedure](nand-ssh-backup.md), which copies files with
   `scp -O`. After completing that procedure, continue with step 3 below.

   The following alternative streams the dumps through SSH. The SD card cannot hold the
   built-in backup. Its BOOT partition is 64 MiB, with about 40 MiB
   free on our image, and a full backup needs about 257 MiB (270 MB).
   The card has no other partition big enough. So the default run, and
   `--dry-run` without `--skip-backup`, stop at the free-space check
   before asking anything. That error may suggest `--skip-backup`. Do
   not use it until you have a checked backup on your computer.

   These SSH steps have not been tried on a miner. Run them on your
   computer, in an empty directory, in bash, dash or zsh on Linux or
   macOS. On macOS, use `shasum -a 256` wherever these steps say
   `sha256sum`. By default `nanddump` leaves out the spare (OOB) area
   and skips bad blocks, which is what the installer does too:

   ```sh
   ssh -n root@<miner> cat /proc/mtd > proc-mtd.txt
   cat proc-mtd.txt
   fail=0
   count=0
   while read -r dev size erase name; do
     case "$dev" in mtd*:) ;; *) continue ;; esac
     dev=${dev%:}
     name=$(printf '%s' "$name" | tr -d '"')
     count=$((count + 1))
     if ! ssh -n root@<miner> "nanddump /dev/$dev" > "$dev-$name.bin" 2> "nanddump-$dev.log"; then
       echo "FAILED: $dev"; fail=1
     fi
     bad=""; bbt=""
     if counts=$(ssh -n root@<miner> "cat /sys/class/mtd/$dev/bad_blocks /sys/class/mtd/$dev/bbt_blocks"); then
       if [ "$(printf '%s\n' "$counts" | grep -c .)" -eq 2 ]; then
         bad=$(printf '%s\n' "$counts" | sed -n 1p)
         bbt=$(printf '%s\n' "$counts" | sed -n 2p)
       fi
     fi
     case "$bad" in ''|*[!0-9]*) bad="" ;; esac
     case "$bbt" in ''|*[!0-9]*) bbt="" ;; esac
     if [ -z "$bad" ] || [ -z "$bbt" ]; then
       echo "FAILED: $dev, cannot read its bad-block counts"; fail=1
     fi
     want=$(printf '%d' "0x$size")
     want=$((want - (${bad:-0} + ${bbt:-0}) * $(printf '%d' "0x$erase")))
     got=$(wc -c < "$dev-$name.bin" | tr -d ' ')
     echo "$dev $name: $got bytes, expected $want (bad blocks: ${bad:-unknown}, table blocks: ${bbt:-unknown})"
     if [ "$got" -ne "$want" ]; then echo "FAILED: $dev is the wrong size"; fail=1; fi
   done < proc-mtd.txt
   if [ "$count" -eq 0 ]; then echo "FAILED: no partitions listed"; fail=1; fi
   if [ "$fail" -eq 0 ]; then echo "ALL DUMPS FINISHED"; else echo "SOME DUMPS FAILED: do not continue"; fi
   grep -ci uncorrectable nanddump-mtd*.log
   sha256sum mtd*.bin nanddump-mtd*.log proc-mtd.txt > SHA256SUMS
   ```

   `ssh -n` keeps `ssh` from reading the rest of `proc-mtd.txt`. Check
   the results:

   - After the sizes, a line says `ALL DUMPS FINISHED`. If it says
     `SOME DUMPS FAILED: do not continue`, delete the directory and
     start again.
   - There is one `.bin` file for every partition in `proc-mtd.txt`.
   - There is no `FAILED:` line. The block checks each dump's size
     itself: `nanddump` leaves out bad blocks and the blocks that hold
     the bad-block table, so the expected size is the partition size
     minus those blocks, counted from the kernel's bad-block counts.
     `sha256sum -c` cannot catch a short dump, because the checksums
     are made from the files as copied.
   - `nanddump` exits 0 even when it hits uncorrectable ECC errors, so
     read the counts. With the 4-bit ECC check passed, they should all
     be 0. Any uncorrectable read in `mtd0` (boot), `mtd1` (uboot),
     `mtd3` (fpga) or `mtd4` (kernel) means that part of the stock
     firmware may not boot after a restore.

   Then run the whole backup a second time, the same way, into another
   empty directory, and compare the two runs:

   ```sh
   (cd ../<first-backup> && sha256sum mtd*.bin) > first-run.txt
   (cd ../<second-backup> && sha256sum mtd*.bin) > second-run.txt
   diff first-run.txt second-run.txt && echo "BOTH BACKUPS MATCH"
   ```

   The last line must say `BOTH BACKUPS MATCH`. If any count is not 0,
   or the two runs differ, stop: the backup cannot be trusted. Keep the
   logs with the dumps. Keep the first backup and continue with it.

   Then make a restore map, one `<partition>:<file>` line per
   partition, and add it to the checksums:

   ```sh
   while read -r dev size erase name; do
     case "$dev" in mtd*:) ;; *) continue ;; esac
     dev=${dev%:}
     name=$(printf '%s' "$name" | tr -d '"')
     echo "$name:$dev-$name.bin"
   done < proc-mtd.txt > RESTORE-MAP.txt
   sha256sum RESTORE-MAP.txt >> SHA256SUMS
   sha256sum -c SHA256SUMS
   ```

   Copy the whole directory to a second disk and run
   `sha256sum -c SHA256SUMS` there too. Only when every check passes,
   continue.

   If you have added a partition with at least 257 MiB (270 MB) free,
   you can use the built-in backup instead, with
   `--backup-dir <dir>/nand-backup`. It keeps the `ERASE` question.
   See [Backup and recovery](#backup-and-recovery) for how to add and
   mount such a partition.

3. **STOP before erasing NAND.** Send Auditor the results package prepared by
   the [SSH NAND backup procedure](nand-ssh-backup.md), and wait for Auditor's
   check-off. This applies whichever backup method was used. Also prepare the
   restore card before erasing NAND.
   Run the dry run, and only after Auditor's check-off run the live install,
   without the built-in backup:

   ```sh
   mujina-install-nand --payload-dir /boot/nand --skip-backup --dry-run
   mujina-install-nand --payload-dir /boot/nand --skip-backup
   ```

   `--dry-run` checks hardware compatibility, confirms microSD boot,
   parses `/proc/mtd`, checks every payload size against its target
   partition, and verifies every SHA-256 checksum without touching
   NAND.

   Review the printed table and type `YES`. With `--skip-backup` there
   is no backup and no `ERASE` question, so the erase starts right
   after `YES`. `--yes` answers `YES` for you.

   Each partition is then erased, written with `nandwrite -p`, read
   back with `nanddump` and checked against its SHA-256. An erase
   error, an uncorrectable ECC read or a hash mismatch stops the
   install with a message naming the partitions already written. NAND
   is then not safe to boot: keep JP4 in the SD position and run the
   installer again or restore the backup.

4. Switch back to NAND boot:

   1. Power off cleanly (`poweroff`, wait for the LEDs to stop, then
      unplug the PSU).
   2. Move jumper **JP4** back to the NAND position.
   3. Remove the microSD card and power the miner on.

### First NAND boot check

On the first boot from NAND, save the kernel log and check UBI, UBIFS and ECC:

```sh
# This check runs on the miner.
set -eu
dmesg > /tmp/first-nand-dmesg.txt
grep -i -E 'ubi|ubifs|nand|mtd|ecc|uncorrect' /tmp/first-nand-dmesg.txt
# No matching error is the expected result; a grep error stops the check.
if grep -i -E '(ubi|ubifs|nand|mtd).*(error|fail|corrupt)|uncorrectable|uncorrected|ECC.*error' /tmp/first-nand-dmesg.txt; then
    echo "NAND or UBIFS error found" >&2
    exit 1
else
    error_status=$?
    [ "$error_status" -eq 1 ]
fi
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

This is a required hardware test. UBI must attach and UBIFS must mount.
The filtered error search must return no errors, and every
`ecc_failures` counter must be 0.
Record corrected bit flips as well. If UBI or UBIFS reports an error or an
uncorrectable ECC read occurs, return to SD boot and investigate.
Then confirm that the expected password or SSH key logs in.

### Backup and recovery

The prepared restore card is `mujina-s9-sdcard-rc3b-restore.img`. For a backup
taken with the [SSH NAND backup procedure](nand-ssh-backup.md#restoring-nand),
use that procedure's restore section. Store the backup in a private folder on your PC, named by
`BACKUP_DIR` (directory mode 700,
files mode 600). **The original NAND dump must never be opened or inspected.
Check its hashes and sizes only.**


Keep your backup directory (and its `SHA256SUMS`) on your computer and
on a second disk. The steps below write the backed-up partitions back.
They have not yet been tested on hardware, and they do not restore any
NAND area that was not backed up. If the original firmware's NAND gave
ECC errors while it was being backed up, the restore writes those
errors back. Our own backup of the original Braiins flash was read by a
kernel set to 1-bit ECC instead of the chip's 4-bit on-die ECC, which
probably explains why it reports many uncorrectable reads, so restoring
the stock firmware exactly is not assured. To restore the original NAND
firmware:

1. Move jumper **JP4** to the SD position, insert the NAND-capable
   microSD card, and boot the miner.
2. Put the backup on the miner. The installer reads the dumps from a
   directory on the miner. Do not use `/tmp`: it is RAM, and a restore
   of about 255 MB does not fit in its 248 MB. Do not use `/boot`
   either: it is 64 MiB. The card as shipped has no other partition
   that can hold the backup.

   For the prepared restore card, skip the partitioning commands below,
   put the card in the miner and continue with mounting `/dev/mmcblk0p3`.

   Otherwise, use a card with an added partition of at least 300 MiB. Not yet
   tried on a miner. The image has no tool for changing partitions, so
   add the partition on a Linux computer, with the card holding the
   Mujina image and at least 1 GB in size. Replace `/dev/sdX` with the
   card, and check with `lsblk` first, because these commands change
   that disk:

   ```sh
   sudo parted /dev/sdX --script unit s mkpart primary ext4 659456 100%
   sudo mkfs.ext4 -L nanddata /dev/sdX3
   ```

   Put the card back in the miner and boot it. There the new partition
   is `/dev/mmcblk0p3`. Nothing mounts it at boot, so mount it by hand
   after every boot:

   ```sh
   mkdir -p /mnt/data
   mount -t ext4 /dev/mmcblk0p3 /mnt/data
   df -k /mnt/data
   ```

   Writing the image to the card again replaces its partition table and
   deletes this partition and everything on it.

   Check with `df -k /mnt/data` that it has at least 300 MiB free. Then
   copy the backup from your computer, from the directory that holds
   it:

   ```sh
   ssh root@<miner> "mkdir -p /mnt/data/nand-orig"
   # Copy exactly the files listed in this backup's checksum manifest.
   scp -O SHA256SUMS $(awk '{ print $2 }' SHA256SUMS) root@<miner>:/mnt/data/nand-orig/
   ssh root@<miner> "chmod 700 /mnt/data /mnt/data/nand-orig && chmod 600 /mnt/data/nand-orig/*"
   ssh root@<miner> "cd /mnt/data/nand-orig && sha256sum -c SHA256SUMS"
   ```

   If your backup came from the installer itself, copy its whole
   `nand-backup-*` directory instead: run `scp -O -r` on that directory
   from the directory that holds it, and put it at
   `/mnt/data/nand-orig`.

   `RESTORE-MAP.txt` lists each `<partition>:<dump-file>` pair. On the
   tested S9i the partitions are `mtd0` boot, `mtd1` uboot, `mtd2`
   u-boot-env, `mtd3` fpga, `mtd4` kernel and `mtd5` rootfs, and each
   dump is named `<device>-<partition>.bin`:

   ```text
   boot:mtd0-boot.bin
   uboot:mtd1-uboot.bin
   u-boot-env:mtd2-u-boot-env.bin
   fpga:mtd3-fpga.bin
   kernel:mtd4-kernel.bin
   rootfs:mtd5-rootfs.bin
   ```

   Check the names against the backup's `proc-mtd.txt`.

3. **STOP: restoring erases NAND.** Wait for Auditor's check-off before
   running the restore without `--dry-run`.
   Check the restore with a dry run first, then re-flash the original
   dumps using the backup's own `SHA256SUMS`:

   ```sh
   mujina-install-nand --payload-dir /mnt/data/nand-orig --map /mnt/data/nand-orig/RESTORE-MAP.txt --skip-backup --dry-run
   mujina-install-nand --payload-dir /mnt/data/nand-orig --map /mnt/data/nand-orig/RESTORE-MAP.txt --skip-backup
   ```

   The dry run must list all six partitions, print
   `All payload SHA-256 checksums verified.` and
   `NAND ECC verified: 4-bit / 512 B`, and end with the `DRY RUN:`
   line, before you run the command without `--dry-run`.

4. Power off, move **JP4** back to NAND, remove the microSD card, and
   power on.

## Configuration reference

Everything is set through environment variables. Out-of-range or
malformed values stop startup with an error instead of being clamped.

| Variable | Default | Allowed | Meaning |
|----------|---------|---------|---------|
| `MUJINA_S9_ENABLE` | unset (off) | `1` | Drive the S9 hashboards. |
| `MUJINA_S9_CHAINS` | auto-detect J6, J7, J8 | connectors 1-8, comma separated | Limit which connectors are used. Without it, plugged boards are found by their plug-detect pins. |
| `MUJINA_S9_VOLTAGE_MV` | `8600` | 7950-9200 | Hashboard supply in millivolts. |
| `MUJINA_S9_VOLTAGE` | `8.6` | 7.95-9.2 | Same in volts; set only one of the two. |
| `MUJINA_S9_FREQ_MHZ` | `250` | 100-650 | BM1387 chip frequency. Raise it only together with voltage and with good cooling. |
| `MUJINA_S9_CHAIN_VOLTAGES` | unset | `chain:volts,...` (7.95-9.2) | Optional per-chain voltage overrides, e.g. `6:8.15,7:8.30,8:8.15`. |
| `MUJINA_S9_CHAIN_FREQS` | unset | `chain:mhz,...` (100-650) | Optional per-chain frequency overrides, e.g. `6:450,7:425,8:450`. |
| `MUJINA_S9_CHIP_FREQS` | unset | `chain:chip[-chip]=mhz,...` (chains 6-8, chips 0-62, 100-650 MHz) | Optional per-chip PLL frequency overrides via unicast writes, e.g. `6:0=425,7:5-10=400`. |
| `MUJINA_S9_MIDSTATES` | `4` | 1, 2, 4 | Midstates per work. 4 enables AsicBoost and needs version rolling (most pools allow it); use 1 otherwise. |
| `MUJINA_S9_CHIP_DIFFICULTY` | `64` | power of two, 1-65536 | Difficulty at which chips report nonces. Higher means fewer, coarser hashrate samples. |
| `MUJINA_S9_TARGET_TEMP_C` | `70` | 50-72 | Closed-loop fan target for the hottest board temperature. |
| `MUJINA_S9_FAN_SPEED` | unset (closed loop) | 50-100 | Fixed fan duty in percent; disables closed-loop control. Cutoffs stay active. |
| `MUJINA_S9_MIN_FANS` | `2` | 1-4 | Fans that must report RPM before boards are powered and while they run. Set to `1` for single-fan conversions. |
| `MUJINA_S9_PROBE_ONLY` | `0` | `0`, `1` | `1`: only enumerate the chips, hold them for `MUJINA_S9_PROBE_HOLD_SECS`, then power off. A hardware check without hashing; it needs no pool. |
| `MUJINA_S9_PROBE_HOLD_SECS` | `10` | 0-600 | Probe mode only: how long probed boards stay powered. |
| `MUJINA_S9_ENUM_RETRIES` | `3` | 0-6 | Extra enumeration attempts when fewer than 63 chips answer. |
| `MUJINA_S9_I2C_BUS` | `/dev/i2c-0` | path | I2C bus of the hashboard voltage controllers. |
| `MUJINA_S9_ALLOW_PARTIAL_CHAIN` | `0` | `0`, `1` | Allow hashing chains with fewer than 63 BM1387 chips (repair boards). By default non-63-chip boards are refused. |
| `MUJINA_S9_DUMP_PIC_CAL` | `0` | `0`, `1` | Read and log factory calibration from PIC flash at startup (strictly read-only; never writes or erases). |
| `MUJINA_S9_AUTOTUNE` | `off` | `off`, `auto`, `force` | Two-stage chain-then-chip autotuner (see [Two-stage autotuner](#two-stage-autotuner)). `off` keeps the manual settings; `auto` loads a valid saved profile, or tunes and saves one; `force` always re-tunes and overwrites the saved profile. |
| `MUJINA_S9_AUTOTUNE_MODE` | `efficiency` | `efficiency`, `balanced` | Autotuner objective: `efficiency` searches 7.95-8.60 V and 350-600 MHz for the lowest modeled wall J/TH; `balanced` searches 8.10-8.90 V and 400-600 MHz in coarser steps, favoring hashrate. |
| `MUJINA_S9_TUNE_PROFILE` | `/boot/mujina-tune.conf` | file path (no `..`) | Path where the converged autotuner profile is saved atomically and reloaded in `auto` mode. |
| `MUJINA_S9_TUNE_MIN_VOLTAGE` | `7.95` | 7.95-8.60 V | Lowest voltage the autotuner may try in any stage (`balanced` keeps its own 8.10 V floor when that is higher). A saved profile below it still loads and runs as saved; the floor applies to the next tune. |
| `MUJINA_POOL_URL` | unset (idle, awaiting pool setup) | Stratum V1 or V2 URL | Pool to mine for. `stratum+tcp://host:port` uses Stratum V1; `stratum2+tcp://host:port` or `sv2://host:port` uses native Stratum V2 over an encrypted Noise connection, optionally with `/<authority_pubkey>` appended. |
| `MUJINA_POOL_USER`, `MUJINA_POOL_PASS` | unset (idle until set), `x` | strings | Pool credentials. Both the pool URL and the worker must be set, or the miner stays idle with hashboards off. |
| `MUJINA_FALLBACK_POOL_URL` | unset | Stratum V1 or V2 URL | Optional fallback pool. Both pools stay connected; mining moves to the fallback after the primary has had no work for 30 s and returns once the primary has been stable for 2 min. Editable in the web UI. |
| `MUJINA_FALLBACK_POOL_USER`, `MUJINA_FALLBACK_POOL_PASS` | primary worker, `x` | strings | Fallback pool credentials. |
| `MUJINA_POOL_AUTHORITY_PUBKEY` | unset | Base58Check key | Stratum V2 authority public key of the primary pool. When set, the pool must prove it holds the matching private key. A key in the URL path takes precedence. Editable in the web UI. |
| `MUJINA_FALLBACK_POOL_AUTHORITY_PUBKEY` | unset | Base58Check key | Same, for a Stratum V2 fallback pool. |
| `MUJINA_ALLOW_UNAUTH_FALLBACK` | `0` | `0`, `1` | `1`: allow an unauthenticated fallback pool after the primary SV2 pool fails authority verification; logs a warning. |
| `MUJINA_DUMMY_SOURCE` | `0` | `0`, `1` | `1`: with no pool configured, hash fixed test jobs from a historical block to check the hashing pipeline. Nothing is sent to any pool, and the dashboard shows "Dummy job source active". Ignored when a pool is configured. |
| `MUJINA_USB_DISABLE` | unset | any value | Skip USB board discovery; set it on the S9. |
| `MUJINA_API_LISTEN` | `0.0.0.0:80` on the S9 image; `127.0.0.1:7785` when starting the daemon directly | address | Listen address of the REST API and web UI. A bare host gets port 7785. |
| `MUJINA_CONFIG_PATH` | `/boot/mujina.env` | file path | Environment file the web UI writes pool settings to. |
| `RUST_LOG` | `warn,mujina_miner=info` | log filter | `debug` adds per-nonce and register details. The contrib init script and example file set `info`. |
| `MUJINA_STOP_BOSMINER` | `0` | `0`, `1` | Init script only: `1` makes `start` stop `bosminer` first. |

`mujina-minerd --help` lists the same variables.

## Pools: fallback and Stratum V2

**Fallback pool.** With `MUJINA_FALLBACK_POOL_URL` set, the daemon
connects to both pools and keeps both connections open, but only the
active pool's jobs are hashed. Mining moves to the fallback once the
primary has had no usable work for 30 s, and moves back after the
primary has delivered work continuously for 2 min, so a flapping
primary cannot bounce the miner back and forth. A disconnect starts the
30 s at once. If the primary stays connected but stops sending work, the
daemon first drops the connection, after 2 min without a new job on
Stratum V1, or 5 min without a new job or an accepted share on
Stratum V2, and the 30 s starts then. Shares always go to the pool that
issued their job. The logic is in
`mujina-miner/src/job_source/failover.rs`.

**Stratum V2.** A pool URL starting with `stratum2+tcp://` or `sv2://`
makes the daemon speak native Stratum V2. The connection is encrypted
with the Noise NX handshake. Without an authority public key the pool is
not authenticated, and the daemon logs a warning; with one (in the URL
path, `MUJINA_POOL_AUTHORITY_PUBKEY`, or the web UI) the handshake fails
unless the pool proves it holds the matching private key.

The daemon opens an extended mining channel, so it can roll the
extranonce. It handles future jobs (NewExtendedMiningJob without a start
time) that SetNewPrevHash activates, share target changes, extranonce
prefix changes, and batched share acknowledgements. If the pool sends
Reconnect naming another host, the daemon ignores that host and
reconnects to the configured pool. The daemon drops and reopens the
connection when the pool has sent nothing for 10 minutes, or, once it
has sent work, when 5 minutes pass with no new job and no accepted
share. A pool may keep one job until the next block, so accepted shares
count as proof that the work is still good. Dropping the connection
clears the jobs, which lets the fallback pool take over. The primary and fallback pools can
each be V1 or V2, in any combination.

The Stratum V2 client is tested against an in-process mock pool over a
real Noise connection, but it has not yet been run against a live
Stratum V2 pool.

## Two-stage autotuner

When enabled (`MUJINA_S9_AUTOTUNE=auto` or `force`), the daemon runs a
two-stage **chain-then-chip** autotuner designed to avoid the shared
voltage-domain drift seen in chip-first tuners:

While tuning, every chain counts nonces at ticket difficulty 16 instead
of 64, four times the nonces for half the counting noise; the normal
difficulty is restored when the tuner locks, including when it gives up
on a chain. Every point is scored on the **whole rig's** modeled wall
J/TH, with the other chains as they last measured, using a conservative
hashrate: the measured ratio to nominal minus one Poisson sigma. The
power model is the same one the dashboard shows. Per chain, in DC watts:

```text
1.028e-4 * chips * MHz * V^2  +  3.8e-3 * chips * V^2
```

plus 12 W for the control board and `0.5 + 7.6 * duty^3` W per fan
(duty from 0 to 1), divided by 0.90 PSU efficiency, with a +0.7 %
wall-meter calibration.

1. **Stage 1 — Chain search:** Every board is first restarted (60 s
   off, back at its configured voltage and clock), all at once, so
   chips that stopped at an earlier start take part in the sweep; one
   check window at the configured settings follows, and chips still
   nearly silent are named in the log. This happens only when a tune
   really runs (`force`, or `auto` without a valid profile), never on a
   saved-profile start. Each active chain then measures its
   starting point (the configured voltage and frequency) as the baseline
   to beat and as the yield reference later points are judged against.
   At a fixed chain voltage a BM1387 chain's own share of wall J/TH is
   close to `V^2`, while shared overhead (control board, fans, PSU
   losses) is amortized by more hashrate, so the efficiency valley is
   the lowest voltage the chain tolerates run at the highest clean
   frequency there. The search therefore *descends* in 50 mV steps at
   constant frequency (one 50 MHz fallback per voltage) down to the tuner
   floor (`MUJINA_S9_TUNE_MIN_VOLTAGE`, by default the PIC floor of
   7.95 V), stopping at the first unclean point, then *ascends*
   in 12.5 MHz steps on the two lowest clean voltages. A lane stops when
   the chain is no longer clean, the score regresses by more than the
   measurement noise, or the modeled rig wall power would pass 1,000 W.
   The board is then restarted again and checked clean at its baseline,
   and the sweep's windows are set aside: the baseline and the two best
   points each get two fresh windows, highest voltage first. Each point
   is reached from the baseline in checked 60 s steps (the clock at the
   baseline voltage, then the voltage down one step at a time). A point
   is rejected by a below-target burst or by a chip giving under 25 % of
   its expected nonces over a whole window (chips already that quiet at
   the baseline after the restart do not count); the board is then
   restarted before the next point, and the same clock one voltage step
   up is queued instead. A board gets at most three such restarts per
   tune (the one before the sweep is not counted), and a point is only
   tried while one is left, so a board never stays at a point that
   stopped its chips; when they run out, the best confirmed point (or
   the baseline) is kept. Only one board is restarted at a time, and
   the others keep scoring against its last measurement. A new point is
   adopted only if it beats the baseline by more than 1 %, and the board
   moves to it in the same checked steps. A chain still hashing clearly
   below nominal gets a short 8.1-8.3 V lane that is kept only if it
   improves the rig J/TH. A board that does not come back from a
   restart, or is not clean after one, keeps its baseline. Points are rejected on sustained duplicate
   (>0.5 %) or HW-error (>0.5 %) rates and on thermal ceilings
   (die <= 75 °C, PCB <= 65 °C), and a starving (browning-out) point is
   abandoned after 30 s.
2. **Stage 2 — Probe, bounded chip trim and lock:** A 240 s probe at
   8.4 V / 350 MHz finds chips with low yield at any clock (dead cores);
   their expected yield is scaled down so they are not trimmed for
   nothing. From each chain's Stage 1 point the tuner then accumulates
   per-chip counters over 240 s windows. Chips duping or erroring at a
   sustained rate are trimmed down in 12 MHz PLL steps (at most three
   ordinary steps). A chip that only lags the chain by more than 3
   Poisson sigmas gets a *trial* trim, kept only if its normalized yield
   measurably rises and reverted otherwise. Strong, clean chips on a
   chain with a duplicate rate under 0.1 % are nudged up one verified
   step per pass in the first four passes, up to +48 MHz at the voltage
   floor and one step elsewhere; a nudge that does not hold is rolled
   back for good. Stage 2 is capped at six passes. A final 300 s window
   compares the profile with the Stage 1 winner on the same score and
   reverts to it if rig J/TH is more than 1 % worse, hashrate drops by
   more than 3 %, or a chip gives under 25 % of its expected nonces over
   the window (leaving out chips that quiet at the baseline). The profile is then written atomically (temp file +
   `fsync` + `rename`) to `MUJINA_S9_TUNE_PROFILE` and the autotuner
   transitions to `locked`, and then stops changing settings. On the
   tested S9i, the autotuner locked all three chains about 75 minutes
   after boot. A 24-hour soak with the saved autotuned profile on the
   final build is reported on [the results page](antminer-s9-results.md#untuned-vs-autotuned-24-hour-comparison).

The chip matrix colors chips by duplicates counted since the tuner
locked, so duplicates provoked by the sweep do not mark a healthy chip;
the Prometheus `mujina_chain_duplicates_total` counter stays cumulative.

Saved profile format (`/boot/mujina-tune.conf`):

```ini
# Mujina Antminer S9 Autotuner Profile
version=1
mode=efficiency
created_unix=1700000000
chain.6.voltage_mv=8200
chain.6.freq_mhz=425
chain.6.chip.12.freq_mhz=413
chain.7.voltage_mv=8300
chain.7.freq_mhz=425
```

With `MUJINA_S9_AUTOTUNE=auto` and a saved profile, the hashboards
still power up at the configured settings (`MUJINA_S9_VOLTAGE`,
`MUJINA_S9_FREQ_MHZ` and the per-chain overrides). Powering up and
clocking a chain straight at a low saved voltage could leave it at about
a third of its hashrate until the next start. The autotuner reports the
stage `resuming` and walks each chain to the saved profile while it
hashes, at the tuning ticket difficulty (16) so every chip gives enough
nonces for one-minute windows. It starts no window until the board's
start ramp (below) is done:

1. Measure the chain at the configured settings (10 s settle + 60 s).
2. Apply the saved clocks, still at the configured voltage, and measure
   again. Clocks are never raised at a lower voltage.
3. Lower the voltage one Stage 1 step (50 mV) at a time to the saved
   voltage, measuring after each step.
4. Restore the normal ticket difficulty and check the chain for 300 s.

A window fails on a burst of nonces below the chip ticket target (more
than 50 a minute on a chain; healthy runs log a handful in hours), when
the chain is below 85 % of its expected hashrate (beyond three sigma of
counting noise), or when at least 3 chips (about 5 % of a board) that
were fine at the configured settings give under 40 % of their expected
nonces in the same window. One or two weak chips do not fail a window:
a marginal chip at about 55 % of normal dips under 40 % in roughly 8 %
of windows by counting noise alone. After every checked window (the
check at the configured settings, the saved clocks, each voltage step,
the final check, the 300 s running checks and the clock steps after a
slow restart), one log line per board names every chip that was silent
or under 40 % of its expected nonces, with its share, the voltage and
the clock: "J8 weak chips at 8.20 V / 450 MHz (configured-settings
check), share of expected nonces: 12 (31 %), 40 (0 %)". There is no line
when no chip is weak. The walk goes on; the restart reason names the
chips that restart a board ("3 chips (12, 40, 60) went silent or far
below expected"). A slow chain can show any one of these without the
others. Below-target nonces never count toward the measured hashrate.

Every board start ramps its clock, at program start and at every
restart (tuner restarts included), with autotune on or off. Work starts
at 300 MHz, or at the configured clock when that is lower, and the clock
steps up 50 MHz after every 10 s of hashing to the configured clock, at
the configured voltage: 300 to 450 MHz takes about 30 s. Per-chip clock
overrides are set once the board is at its configured clock, and the
expected hashrate follows the clock running. Thermal, fan and fault
protection keep working during the ramp, and the page shows the board as
warming up ("Raising the clock on J8"). The ramp is a precaution, not a
proven cure. On the test miner, a board that was slow from its first
minute was fine after a restart that began at 300 MHz. Another slow
start, after a service restart rather than a cold start, was fixed by an
ordinary restart at 450 MHz.

Each hashboard is judged on its own; the others keep hashing, and fans
and thermal protection stay on. When a board fails, that board alone is
restarted: its supply is turned off, then it is reset, enumerated and
brought up again at the configured voltage. Restarts are counted by
cause, each with its own budget of two per board per run, so a board
restarts at most four times in a run however long it runs:

- **Not clean at the configured settings** (the first check at the
  configured settings, or a checked clock step after a slow restart,
  failed). These restarts never change the walk target: a board that
  recovers still walks to the saved voltage.
- **The saved settings didn't hold** (on the walk, or while watching).

For each cause:

1. The first restart keeps the supply off for 60 s and comes back at the
   configured clocks, through the start ramp.
2. The second keeps it off for 60 s too, comes back at 300 MHz and steps
   the clock up 50 MHz at a time to the configured clock, checking each
   step for 60 s (a stronger retry than the start ramp).

These are precautions, not a proven cure; the values are named constants
at the top of the restart code. On the test miner, one stuck board stayed
slow after its supply was off for 6 to 16 s, while about a minute off at
the wall brought all three boards back (one try of each). Turning one
board off in software has not been shown to equal a wall power cut. A
board that is not hashing within 120 s of its supply coming back on
counts as a failed restart. A stop or reboot during the off time ends
the restart at once and leaves the supply off. A board that is not clean at the
configured settings is restarted before it walks down, and walks to the
saved voltage once it is clean, also after the slow restart. When the
saved settings don't hold, the first restart for that cause walks to the
saved voltage again; the second (slow) one ramps the clock back up and
then walks to 8.00 V instead, when 8.00 V lies between the saved and the
configured voltage. If 8.00 V fails too, or there is no fallback to try,
it stays at the configured settings. A board still slow after both
restarts for not being clean is left at its best working clock and
reported below expected. Clocks are
never raised at a lower voltage or above the saved clocks. Once a board holds the saved settings (or
8.00 V), it is watched in 300 s windows. A sustained shortfall below
90 % of the expected rate, or a burst of below-target nonces, counts as a
failure. Dropped chips count only when at least 3 of the same chips are
weak in two windows in a row: a 24-hour run has about 280 windows per
board, so a few marginal chips can line up in one window by chance.
Time without work, a pool reconnect or a board that is off restarts the
window instead, and so does a restart, which also clears the previous
window's chips.

Known issue (2026-12-23): with build `f40c4b1`, starting straight at
the saved 7.95 V left boards slow every time it was tried. The walk
above, which starts at the configured 8.20 V and steps down, is the
fix. On the final build, nine start-up tests on one S9i (three cold
starts, three service restarts and three reboots) all passed, and none
needed a board restart (see
[Antminer S9 results](antminer-s9-results.md)). The start ramp is a
precaution, not a proven cure, and the cause of the slow boards is still
unproven. In our earlier test, a stuck board needed the miner turned
off at the wall for about a minute and a start at 8.20 V.

The saved profile file is never changed. Each chain's
`autotuner.chains[]` entry in the API reports `saved_voltage_v`,
`resume_state`, `resume_reason` and `resume_since_unix`:

| `resume_state` | Meaning |
|---|---|
| `walking` | Still on its way to the saved settings. |
| `restarting` | The board is being restarted. |
| `held` | Running the saved settings. |
| `fallback` | Running 8.00 V because the saved voltage didn't hold. |
| `baseline` | Back on the configured settings because the tuned settings didn't hold. |
| `below_expected` | Still below its expected speed after the last restart. `resume_reason` ends with "Turn the miner off at the wall for about a minute, then turn it back on." |

The log says "Tuned settings didn't hold after restart" with the voltage.

To start over, use **Force New Autotune** on the Autotuner card of the
web UI (it asks "For real?" before it acts) or
`POST /api/v1/autotune/reset`. Either one deletes the saved profile and
restarts the tuner from Stage 1 within a few seconds, without a reboot.
When `MUJINA_S9_AUTOTUNE=off`, or before any hashboard is hashing, the
request is refused with HTTP 409 and an error that the web UI shows,
and nothing is changed. The new tune starts from the configured
voltage, frequency and per-chain settings, not from the deleted
profile's winner.

On load, the parser enforces a 16 KiB size cap, rejects control bytes
and path traversal (`..`), and bounds-checks every chain index (1-8),
chip index (0-62), voltage (7950-9200 mV), and frequency (100-650 MHz).
Malformed or incomplete profiles are rejected cleanly with a warning
and fall back to re-tuning in `auto` mode.

Live autotuner status (`mode`, `profile_mode`, `stage`,
`profile_path`, `profile_loaded`, `profile_saved`, and per-chain
voltage, base frequency, trimmed/nudged chip counts, and lock state) is
exposed under `autotuner` on `GET /api/v0/boards/antminer-s9` and
`GET /api/v0/miner`.

## Safety behavior

- **Auto-detection.** Plugged hashboards are found by the plug-detect
  pins on J6, J7 and J8. A connector without a board is skipped.
- **Fans first.** Fans run at 70 % before any board is powered, and no
  board is powered unless `MUJINA_S9_MIN_FANS` fans report RPM.
- **Closed-loop fans.** While hashing, fan duty follows the hottest
  board temperature with a PI loop toward 70 °C
  (`MUJINA_S9_TARGET_TEMP_C`, 50-72 °C), goes to 100 % at 8 °C above the
  target, and never drops below 50 % while boards are powered.
- **Thermal cutoff.** Each board's temperature sensor (behind chip 61 or
  62) is read every 2 s. A die at 85 °C or above, a board at 75 °C or
  above, or five failed reads in a row stop every board, turn off their
  DC-DC converters, and set the fans to 100 %.
- **No sensor, no hashing.** A board whose sensor cannot be found or
  read at startup is not hashed.
- **Fan loss.** If fewer than `MUJINA_S9_MIN_FANS` fans spin for about
  6 s while boards are powered, every board stops.
- **Clean shutdown.** On SIGINT/SIGTERM, on bring-up errors and on drop,
  hashboards are powered off. If the process dies without cleanup, each
  voltage controller cuts power about 10 s after its last heartbeat.
- **Fail-safe fans.** On exit the fans are left at 100 %.
- **Limits.** Voltage is limited to 7.95-9.2 V and frequency to
  100-650 MHz. A voltage controller with unknown firmware is left
  unpowered and is never reflashed.

## Building from source

On a Linux build host with Rust and an `armv7l-linux-musleabihf` cross
toolchain (for the C parts of the dependency tree):

```sh
rustup target add armv7-unknown-linux-musleabihf
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=armv7l-linux-musleabihf-gcc
export CC_armv7_unknown_linux_musleabihf=armv7l-linux-musleabihf-gcc
cargo build --release --locked --target armv7-unknown-linux-musleabihf --bin mujina-minerd
```

The binary is `target/armv7-unknown-linux-musleabihf/release/mujina-minerd`.
Check it with `file`: it should say `ELF 32-bit ... ARM ... statically linked`.

The SHA-256 of the binary depends on the folder the source is built in,
because a dependency records its build path inside the binary. Two
builds of the same commit match only when they were built in the same
folder, so a different hash does not by itself mean a different build.

## Bring-up sequence

1. Set the fans to 70 % (or `MUJINA_S9_FAN_SPEED`) and wait until enough
   fans report RPM.
2. For each connector with a board present (plug-detect GPIO): reset the
   s9io core, check its version, set 115740 baud, and hold the chips in
   reset.
3. Reset the PIC, start its application, and check its firmware version
   (0x03). Program the voltage, enable the DC-DC converter, and start a
   1 s heartbeat.
4. Power-cycle the chips, release reset, and broadcast a read of the
   chip address register. Retry until 63 BM1387 chips answer.
5. Send `CHAIN_INACTIVE` and assign addresses 0, 4, ..., 248, then read
   them back to verify. Probe mode (`MUJINA_S9_PROBE_ONLY=1`) stops here
   and turns the boards off after `MUJINA_S9_PROBE_HOLD_SECS`.
6. Set the chip PLLs, then switch the chips and the FPGA to 1562500 baud
   and check that all 63 chips still answer.
7. Set the ticket mask, the FPGA work timer and the midstate count, and
   send one empty work per core to start the cores.
8. Find the temperature sensor behind chip 61 or 62 (TMP451, ADT7461,
   NCT218 or TMP42x). A board without a working sensor is not hashed.
9. Start one hash thread per board.

## Hardware interfaces

| Function             | Interface                                            |
|----------------------|------------------------------------------------------|
| Chip commands, work  | s9io core per connector JN, UIO `chainN-*` windows    |
| Fans                 | `fan-control` UIO window: RPS x4 at 0x00, PWM at 0x10 |
| Hashboard voltage    | PIC16F1704 on `/dev/i2c-0`, address 0x50 + N - 1       |
| Hashboard reset      | sysfs GPIO 888 + N - 1 (low = reset)                 |
| Hashboard present    | sysfs GPIO 897 + N - 1 (high = present)              |

The S9 uses connectors J6, J7 and J8.

On standalone SD images using the Braiins 22.08.1 `s9io` 1.0.2
bitstream (build `0x5FCA47E9`), U-Boot must configure both Zynq-7010 PL
clocks `FCLK0` (`0xf8000170`) and `FCLK1` (`0xf8000180`) to 100 MHz
(`0x00200500`, unlocking SLCR `0xf8000008` = `0xdf0d` and re-locking
`0xf8000004` = `0x767b`) before loading `system.bit.gz`. Leaving the PL
clocks at 50 MHz results in 0-byte chip RX during enumeration; setting
100 MHz brings up all three chains cleanly on first try.

### Credits

Parts of the S9 driver are adapted from the Braiins Open-Source
Initiative, Copyright (C) 2019 Braiins Systems s.r.o., licensed
GPL-3.0-or-later: the `bosminer-am1-s9` driver (PLL divider search,
register layouts, PIC protocol, sensor probing and unit-test vectors)
and the `zynq-io-am1-s9` FPGA design and its `s9io` register map
and its s9io 0.2 VHDL source (work-FIFO reset timing).
Braiins' PIC code in turn credits Bitmain's GPL-3.0 `bmminer`. The
U-Boot SD-boot environment starts from OpenWrt's
`120-antminer-s9-restore-sdboot-capability.patch`. Braiins and OpenWrt
do not endorse this port.

The Mujina favicon is from mujina.org (256foundation/mujina-website).
The header wordmark appears to be drawn from the Bridge OFFicer
typeface by Iconian Fonts, which is free for noncommercial use. Both
remain the property of their owners and are not covered by this
repository's license.

## Tuning takeaways

Empirical results from manual per-chain and per-chip sweeps on one
live-tested S9i with three 63-chip boards, made before the autotuner
existed and before the work FIFO fix, so their hashrates are lower than
later runs at the same settings. Treat the numbers as a starting point
for your own unit, not as guaranteed settings. Wall power is measured at
the wall, so it includes the PSU and fans. Efficiency (J/TH) is wall
watts divided by hashrate.

### Measuring hashrate

- Compare settings with the **nonce-rate hashrate**: the `valid_nonces`
  rate of each chain times the chip difficulty times 2^32. The API
  hashrate can vary between runs and builds, so API-based J/TH is less
  reliable for comparisons.
- `below_target` counts nonces whose hash reached difficulty 1 but not
  the chip ticket difficulty. A healthy chain reports 0. A rising
  `below_target` on a chain or chip means chips are browning out, for
  example when the voltage is too low for the frequency. Before this
  counter existed, such nonces inflated `valid_nonces` and the reported
  hashrate several times over while the pool share rate stayed flat.
- `expected_nonces` (per chip, in the chips API and in `/api/v1/feed`)
  is the number of valid nonces the chip should have returned: each
  second of hashing adds what its clock gives at the ticket difficulty in
  force (114 cores x MHz x 10^6 / (difficulty x 2^32)), and idle time
  adds nothing. It starts from zero together with `valid_nonces`, also
  when a board restarts, so the two stay comparable across clock and
  difficulty changes. Take two snapshots (for example at 1 h and at 6-8 h)
  and divide the `valid_nonces` difference by the `expected_nonces`
  difference to get each chip's yield over that span. Each chain also
  reports its `below_target` total in the feed.

### Voltage and frequency

| Setting | Wall W | Nonce TH/s | Nonce J/TH | Notes |
|---------|-------:|-----------:|-----------:|-------|
| 350 MHz / 8.30 V uniform | ~577 | ~6.5 | ~86 | Quiet, cool overnight profile. |
| 450 MHz / 8.30 V uniform | ~732 | ~8.3-8.4 | ~87-88 | Reference point. |
| 450 MHz, `MUJINA_S9_CHAIN_FREQS=6:475,7:450,8:475` | ~757 | ~8.7 | ~87 | More hashrate, same efficiency, hotter. |
| 450 MHz / 8.20 V uniform | ~683 | ~6.6 | ~103 | One chain browned out (`below_target` in the thousands). |
| 450 MHz / 8.20 V, `MUJINA_S9_CHAIN_FREQS=7:375` | ~679 | ~7.6-8.0 | ~85-87 | Browned-out chain recovered; ~53 W below the reference. |

- Lowering the voltage on the stronger chains by 0.05-0.10 V with
  `MUJINA_S9_CHAIN_VOLTAGES` cost more hashrate than it saved in watts.
- In these sweeps, no per-chain setting clearly beat uniform 450 MHz /
  8.30 V on efficiency. The useful trade-off was power: the 8.20 V
  profile with the weak chain slowed down used about 53 W less at
  similar J/TH. After the work FIFO fix, 450 / 375 / 450 MHz at 8.20 V
  measured 76.0 J/TH (see
  [antminer-s9-results.md](antminer-s9-results.md)); the uniform
  450 MHz / 8.30 V setting was not measured again after the fix.
- Chains differ. On the tested unit one chain browned out as a whole at
  8.20 V / 450 MHz while the other two stayed healthy.

### Per-chip profiling and tuning

1. Run the miner at the settings you want to profile.
2. Fetch the per-chip counters:
   `curl -s http://127.0.0.1:7785/api/v0/boards/antminer-s9/chips`
3. For each chain compare `valid_nonces` per chip against the chain
   median, and look for chips with non-zero `below_target`. Chips that
   collect `below_target` first are the first to brown out.

Findings:

- `below_target` per chip locates brownouts well. On the tested unit two
  chips of the weak chain flagged first at 8.20 V / 450 MHz.
- The chips with the lowest `valid_nonces` at nominal voltage were not
  the chips that browned out under undervolt.
- Per-chip fixes with `MUJINA_S9_CHIP_FREQS` did not help:
  - Slowing only the two chips that flagged `below_target` moved the
    brownout to another chip and lowered that chain's output.
  - Slowing the chips with the lowest baseline `valid_nonces` changed
    nothing measurable.
  - Raising the strongest chips of the weak chain lowered its output.
- Lowering the whole chain's frequency with `MUJINA_S9_CHAIN_FREQS`
  recovered the browned-out chain (`below_target` back to 0). Brownout
  behaved as a chain-wide effect.
- Keep the FPGA work cadence unchanged when tuning; per-chip overrides
  pace work for the fastest chip on the chain.

## Web UI and live data feeds

`mujina-minerd` serves a small status dashboard and live telemetry
feeds on `MUJINA_API_LISTEN`. The S9 SD and NAND image listens on all
network interfaces, `0.0.0.0:80`, by default. To allow only local access,
set `MUJINA_API_LISTEN=127.0.0.1:80`; to allow network access, set
`MUJINA_API_LISTEN=0.0.0.0:80`. See [Security](#security).
Starting the daemon directly without this variable uses `127.0.0.1:7785`.

> **The web UI has no login.** Anyone who can reach the port can change
> the pool and worker (and so redirect your hashrate), change the fan
> mode, start a new autotune, or reboot the miner. The checks under
> Security controls only stop other websites from doing this through
> your browser. Expose the port only on a network you trust, for
> example through an SSH tunnel, and never forward it to the internet.
> If you restrict the listener to local access, run this on your computer and
> then open <http://127.0.0.1:7785/> in your browser:
>
> ```sh
> ssh -N -L 7785:127.0.0.1:7785 root@<miner>
> ```

### Dashboard

The page at `/` refreshes every 5 s and shows:

![Full Mujina S9 dashboard at desktop width, status Hashing, all three chains hashing cleanly](images/dashboard.png)

*Dashboard on one Antminer S9i running the final build c6507db, captured
Dec 24, 2026, 11:35 PM ET. Power and efficiency are the page's own
estimates from its power model, not wall-meter readings. Pool addresses,
worker names, the power price and the cost are hidden.*

- **Header:** the Mujina wordmark (links to mujina.org), the current
  miner state with its reason and autotuner progress, the time of the
  last update, and a **Reboot Miner** button (asks for confirmation).
- **Summary cards:** total hashrate with 5 min / 1 h / 1 day averages;
  the total is the sum of the chains' own rates below, and the averages
  and every efficiency figure use the same verified nonces, each counted
  at the chip ticket difficulty in force when it was found (pool shares
  are too few to measure an S9 closely: about one per second per board,
  so a 15-minute average can be off by about 2 %);
  estimated power, energy used since boot and its estimated cost, with
  a **Power price, $ per kWh** field at the bottom right of the card;
  estimated efficiency with
  the best value since boot and 5 min / 1 h / 24 h averages; uptime and last
  boot time; and the autotuner stage with a **Force New Autotune**
  button (asks "For real?" before it acts).
- **Pool & Shares:** one row per pool with its status badge, URL,
  worker, difficulty and submitted / accepted / rejected / stale shares.
  A fallback pool row appears when one is loaded or saved. A fallback
  saved for the next start shows a **Not loaded** badge and "Applies
  after reboot"; if the saved fallback differs from the loaded one, the
  loaded pool keeps its real status and a note names the saved one; a
  fallback cleared in the settings shows "Removed after reboot" while
  it is still loaded. **Edit** opens the
  pool form (primary and fallback URL, worker, password and optional
  Stratum V2 authority key). **Save** writes the settings to
  `MUJINA_CONFIG_PATH` and offers **Reboot Now**, because pool changes
  apply on the next start. Saved passwords are never sent back to the
  browser; leaving a password field empty keeps the saved one.
- **Hashboards:** per chain status, voltage, base frequency, hashrate
  (measured from that chain's own verified nonces over the last minute;
  it reads "measuring" for the first 30 s of hashing),
  estimated power, PCB and die temperature, valid nonces / duplicates /
  hardware errors, and the number of chips the autotuner trimmed or
  nudged.
- **Cooling:** fan RPM and duty, and **Auto** / **Manual** fan control.
  Manual mode takes 50-100 %, applies at once and lasts until the next
  restart. A board running well above the fan target forces manual mode
  back to 100 % until it cools down.
- **Best Share & Blocks:** best share difficulty this session and all
  time, blocks found, share accept rate and pool difficulty.
- **Chip Health Matrix:** one tile per chip, colored clean, trimmed,
  lagging or error. Duplicates count from the moment the autotuner
  locked, so duplicates provoked by the tuning sweep do not mark a
  healthy chip. A chip is lagging when, over about the last 10 minutes
  of hashing, it returned under half the share of its expected nonces
  that its board did (its clock, the ticket difficulty and time without
  work are allowed for). A chip is judged only once it should have
  returned 40 nonces in that span, and the span starts again when a
  board restarts, so a chip that stops turns lagging within minutes and
  one that recovers turns green again. The tile's tooltip shows the
  recent share.
- **Footer:** links to the data feeds, the Swagger UI and the source
  repository, and a light / dark theme toggle. Dark is the default; the
  choice is stored in the browser.

Green confirmations fade after a few seconds. Errors, and the reboot
prompt after a pool save, stay until dismissed or replaced.

### Power price and cost since boot

The Est. Power card shows the energy used since boot with its cost, for
example "1.2 kWh · $0.22". The cost uses the miner's estimated power,
not a wall meter. Until you save a price it uses a US average of
$0.18 per kWh, and the field's label reads **US average, $ per kWh**
instead of **Power price, $ per kWh**. That is
the US residential average of 18.10 cents/kWh for the 12 months ending
October 2026 (preliminary), from the EIA Electric Power Monthly,
Table 5.3, released December 22, 2026.

- Type a price and press Enter or leave the field to save it. It
  applies at once: no restart, and it has nothing to do with hashing.
  Escape puts the saved value back.
- Prices from 0 to 10 dollars per kWh with up to four decimals are
  accepted; 0 shows a cost of $0.00. Clearing the field and saving
  removes the saved price and goes back to the US average.
- The price is saved on the miner in `mujina-power-price.json`, next to
  the records file, so it survives a restart and shows on every device.
  It is a setting, not a record: nothing else clears it. A missing or
  unreadable file means the US average.
- The page sends it as `POST /api/v1/power-price` with
  `{"usd_per_kwh": number}` or `{"usd_per_kwh": null}`, with the same
  same-origin and `X-Mujina-Action` checks as the other settings.

### Hashboard switches

Each row of the Hashboards table has an **On** / **Off** switch beside
the board's name. The rows are always in connector order (J6, J7, J8),
whatever each board's state. A switch does not turn a board on or off
straight away: it saves the choice, and the miner uses it **the next
time it starts**.

![Hashboards table with J6, J7 and J8 all switched on and Hashing, with voltage, base frequency, hashrate, estimated power, temperatures, nonce counts and chip trim, above the chip health matrix for the three chains](images/hashboards.png)

*Hashboards and chip health on one Antminer S9i running the final build
c6507db, captured Dec 24, 2026, 11:35 PM ET. Per-board power is the page's
own estimate from its power model, not a wall-meter reading. No private
details appear in this part of the page.*

- The choice is saved as `MUJINA_S9_CHAINS_OFF` in the env file at
  `MUJINA_CONFIG_PATH`: a comma separated list of the connectors that
  stay off, for example `MUJINA_S9_CHAINS_OFF=7`. Only that line
  changes, and the file is replaced atomically. When every board is on
  the line is removed. Unset or empty means every board is on, as
  before this setting existed. You can also set it by hand.
- It is a separate setting from `MUJINA_S9_CHAINS`. That one lists the
  connectors the miner looks at; a board left out of it is not seen at
  all, so it could not be shown as off or switched back on.
- Turning a board off asks for confirmation first.
- While a change is waiting, the board's row says so (for example "On
  now, off after restart") and the card shows **Applies at next start**
  with an **Apply now** button. Apply now reboots the whole miner after
  a confirmation; all hashboards stop for about a minute. Flipping the
  switch back clears the pending note.
- At start, a board that is switched off gets no work and its supply is
  turned off explicitly. The other boards, the fans and the thermal
  protection work as normal.
- A switched-off board shows **Off** in the Hashboards table, not a
  fault, and is left out of the expected hashrate, the estimated power,
  the chip health matrix and the below-expected warning.
- With every board off the miner state is `hashboards_off` (shown as
  **Off**, "All hashboards are off"), not a fault. The switches stay
  available so a board can be switched back on.
- The autotuner skips a switched-off board but keeps its lines in the
  saved profile. Switching the board back on uses them; it does not
  start a new tune. **Force New Autotune** keeps them too.
- The switches are sent as `POST /api/v1/hashboard` with
  `{"chain": 7, "on": false, "confirm": true}` (`confirm` is needed
  only to turn a board off). It has the same Host and Origin checks as
  the other control endpoints. It answers 400 for a board that is not
  in this miner, 409 while another change is being saved or the miner
  is rebooting, and 500 when the setting could not be saved, in which
  case nothing was changed. `/api/v1/feed` lists the boards under
  `hashboards`, each with `chain`, `on` (this run) and
  `on_after_restart` (the saved choice).

### Endpoints

| Endpoint | Format | Purpose |
|----------|--------|---------|
| `GET /` | HTML | Status dashboard described above. |
| `GET /api/v1/feed` | JSON | Live telemetry feed for Home Assistant, Grafana and scripts (`schema_version` 1). |
| `GET /metrics` | Prometheus 0.0.4 | Metrics such as `mujina_miner_state`, hashrate, estimated power and efficiency, chain temperatures, voltages, frequencies and errors, fan RPM and PWM, and pool shares. |
| `POST /api/v1/config` | JSON | Validates and atomically saves the primary pool (`pool_url`, `pool_user`, optional `pool_pass` and `pool_authority_pubkey`) and the fallback pool (`fallback_pool_url`, `fallback_pool_user`, `fallback_pool_pass`, `fallback_pool_authority_pubkey`) to `MUJINA_CONFIG_PATH`. An optional `autotune` field sets `MUJINA_S9_AUTOTUNE`. Changes apply after a restart. |
| `POST /api/v1/fan` | JSON | `{"mode": "auto"}` or `{"mode": "manual", "percent": N}`. Applies on the next monitor tick and lasts until restart. Values below the 50 % floor are raised to it. |
| `POST /api/v1/autotune/reset` | JSON | Deletes the saved autotune profile and restarts the tuner from Stage 1; 409 when autotuning is off or no board is hashing. |
| `POST /api/v1/reboot` | JSON | Requires `{"confirm": true}`; powers the hashboards off cleanly, then reboots. |
| `GET /api/v0/...`, `/swagger-ui` | JSON, HTML | The general Mujina REST API and its OpenAPI browser; see [api.md](api.md). |

### Miner state model

The header, `/api/v1/feed` and `/metrics` report one explicit state
plus a human-readable `state_reason`:

- `booting`: the daemon is starting up or warming the hashboards.
- `awaiting_pool_setup`: no pool URL or worker is configured, or the
  primary pool's settings are invalid (for example a malformed Stratum
  V2 address or authority key edited by hand); the hashboards stay off.
  The reason, and `pool.setup_error` in the feed, say what is wrong
  without showing the URL, worker or password. An invalid fallback pool
  is skipped instead: the miner mines on the primary without failover
  and reports the problem the same way.
- `tuning_chains`: autotuner Stage 1, sweeping chain voltage and base
  frequency.
- `tuning_chips`: autotuner Stage 2, trimming per-chip frequencies.
- `warming_up`: hashing, but a chain has no measured hashrate yet (its
  first 30 s of work, counted again from the end of the start ramp), is
  ramping its clock up after a start, or its hashboard is restarting.
- `running` (shown as **Hashing**): all detected chains are hashing
  cleanly on the configured pool. A chain hashing normally shows
  `hashing` in the Hashboards table; its feed `status` stays `running`.
- `degraded`: mining paused (see [the known
  issue](#known-issue-the-api-pause-does-not-pause-mining)), a chain
  offline, the pool disconnected, a fan at 0 RPM, elevated hardware
  errors, tuned settings that didn't hold after a restart ("Tuned
  settings didn't hold after restart: J7 is running at 8.20 V instead of
  7.95 V"), or hashing below 80 % of the rate the chip clocks should
  give ("Running below expected speed: 3.4 of about 9 TH/s"). Only
  measured nonces count, never power, and only boards that are on.
- `fault`: thermal cutoff, fan failure, or all hashboards stopped.
- `rebooting`: graceful shutdown and reboot in progress.

The header box is called **Miner status**. Saved-profile problems are
also shown on the Autotuner card ("Tuned settings didn't hold" instead
of "Locked (saved)").

Each `chains[]` entry of the feed carries
`expected_ths`, `saved_voltage_v`, `resume_state`, `resume_reason` and
`resume_since_unix`, and a `status` of `stopped`, `tuning`,
`restarting`, `warming_up`, `below_expected` or `running`.

#### Known issue: the API pause does not pause mining

`PATCH /miner` with `{"paused": true}` succeeds and the status then says
"Mining is paused", but the hashboards keep hashing. They stay powered
and hot, so never treat a "paused" miner as safe to touch: switch it off
at the wall first. The dashboard has no pause button, so this affects
API users only. To stop mining, stop the service or switch the miner
off.

### Estimated power and efficiency

The Antminer S9 has no PSU or hashboard current sensor, so the UI and
feeds report **Est. Power (W)** and **Est. Efficiency (J/TH)** from a
model of each running chain's voltage, chip frequencies and chip count,
plus fan duty. The model lives in `mujina-miner/src/board/s9_power.rs`;
the autotuner uses the same one. It was calibrated against a wall meter
on the tested S9i (see [Two-stage autotuner](#two-stage-autotuner) for
the formula). Estimated values are flagged `estimated: true` in JSON
and `Est.` in the UI.

The best efficiency is a since-boot value: it starts empty every time
the program starts, the same clock as "Since boot" under Est. Power.
It is only recorded once tuning has finished (autotuner locked or
disabled) and the miner has then hashed steadily for an hour, and it is
the average over that hour, so a short lucky window cannot set it. The
hour starts again after the autotuner locks and after any gap in the
power samples. Only the all-time best
share difficulty and the number of blocks found survive a restart. They
are kept in `mujina-records.json` next to `MUJINA_CONFIG_PATH`
(normally `/boot/mujina-records.json`). A records file from an older
build may still hold a best efficiency; it is ignored and dropped at the
next save.

### Security controls

- All HTML, CSS, JavaScript and icons are embedded in the binary at
  compile time; the page loads nothing from other sites.
- The page, its scripts and its stylesheet are sent with
  `Cache-Control: no-cache` and an ETag, so after an update the browser
  loads the new page on the next refresh; an unchanged file costs only a
  bodiless 304. Images are cached for a day. API responses are
  `no-store`.
- The dashboard is served with a strict `Content-Security-Policy` (no
  `unsafe-inline` or `unsafe-eval`), `X-Content-Type-Options: nosniff`,
  `X-Frame-Options: DENY` and `Referrer-Policy: no-referrer`.
- DOM updates use `textContent` and `createElement` only (no
  `innerHTML`).
- Requests whose `Host` header is not an IP address, `localhost` or a
  `.local` name are refused, which blocks DNS-rebinding attacks.
- State-changing `POST` endpoints require `X-Mujina-Action: 1` and a
  same-origin `Origin` or `Referer` matching `Host`. The config
  endpoint also requires `Content-Type: application/json`, validates
  every field against a strict allowlist (rejecting shell
  metacharacters), and writes the file atomically (temporary file,
  `fsync`, `rename`, mode `0600`). Pool passwords are never returned.

## Troubleshooting

| Message or symptom | Cause and fix |
|--------------------|---------------|
| The daemon starts but never mentions the S9. | `MUJINA_S9_ENABLE=1` is not set, or no pool is configured (the log shows `Awaiting pool setup`). Set `MUJINA_POOL_URL` and `MUJINA_POOL_USER`. |
| Pool changes saved in the web UI have no effect. | They apply on the next start, so reboot. With the init script, check that `/etc/mujina-minerd.env` does not set `MUJINA_CONFIG_PATH` to another file (see [Persistent install](#persistent-install)). |
| `no hashboard came up` | No board detected, or bring-up failed on every board. Check the ribbon cables and the `Chain bring-up failed` lines above. |
| `No hashboard on this connector.` | Normal for an empty connector. |
| `only N fan(s) report RPM` | Fans not spinning or not connected. Fix the fans, or lower `MUJINA_S9_MIN_FANS` if fewer fans are fitted. |
| `no s9io core answered` | The FPGA bitstream is not loaded or the UIO names differ. Check `/sys/class/uio/`. |
| `PIC version mismatch on chain N: reported 0x.., expected 0x03` | Unsupported voltage controller firmware; the board is left unpowered. |
| I2C errors from the voltage controller | Another miner still uses `/dev/i2c-0`. Stop it. |
| Fewer than 63 chips answer enumeration | Reseat the ribbon cable; check the board's power. `MUJINA_S9_ENUM_RETRIES` adds attempts. |
| `after switching to 1562500 baud only N of 63 chips answered` | Communication broke at the higher baud rate. Note the CRC error count in the message. |
| `no temperature sensor answered` | The board is not hashed without thermal protection. Probe mode still works for a hardware check. |
| `version-rolling bits` | The pool does not allow enough version rolling for 4 midstates. Set `MUJINA_S9_MIDSTATES=1`. |
| `CHAIN SHUT DOWN` / `Chain fault` | A thermal, sensor or work FIFO fault. Check airflow and temperatures; boards stay off until restart. |
| `Fan failure: stopping all chains.` | Fans stopped reporting RPM. Check fans. |
| `J… is still below its expected speed after the last restart` | A hashboard stayed slow at its configured settings after its software restarts (60 s with its supply off each). Turn the miner off at the wall for about a minute, then turn it back on. This helped once on the test miner; it is not a proven cure. |
| `hw_errors` rising | Nonces that fail software verification: unstable chips, often frequency too high for the voltage, or heat. Lower `MUJINA_S9_FREQ_MHZ`. |
| `duplicates` rising | Nonces the chips reported again for the same work. They are dropped and are not hardware errors. |
| `Chain responses dropped for bad CRC.` | Signal integrity problem on the chain. |
| Hashrate reads 0 right after start | Normal until the first nonces are verified. |
