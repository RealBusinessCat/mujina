# Mujina S9 release notes: Release 2026-12-29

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

### Fallback pools

If the primary pool is unreachable, the miner may fail over to a configured fallback pool that has no authority key. Only an authority-key failure blocks this fallback, unless `MUJINA_ALLOW_UNAUTH_FALLBACK=1` is set.

If the primary SV2 pool fails authority verification, the miner refuses to
switch to an unauthenticated fallback pool (Stratum V1 or Stratum V2 without an
authority key). It keeps retrying the primary pool. The refusal remains until
the primary pool passes authentication again. A fallback SV2 pool that has its
own authority key can still be used, and ordinary network failures still allow
the configured fallback.

To allow an unauthenticated fallback after an authority failure, add this line
to `/boot/mujina.env` and restart the miner service:

```sh
MUJINA_ALLOW_UNAUTH_FALLBACK=1
```

Only `1` enables this option. The miner logs a warning when it uses this option.
Remove the line or set it to `0` to refuse such fallback again. Both configured
pools still open standby connections at startup, as before; this option controls
which pool's work the miner uses.

Logs hide user information and passwords embedded in pool URLs, as well as pool
passwords. On SD boots, `/boot` is mounted with files readable and writable only
by root (mode 600), and NAND stores `/boot/mujina.env` with mode 600.

## Login changes

This release has no first-boot setup page. The serial console and SSH
accept the default root password, and SSH key login remains available.

On every boot, the miner adds valid SD keys to
`/etc/dropbear/authorized_keys` and keeps all existing keys, including those
added later over SSH. To remove a key, edit the miner's
`/etc/dropbear/authorized_keys`, not the SD file. Deleting it only from SD does
not revoke it; remove it from SD as well so that the next boot does not add it again.

Every default NAND installation mounts the new NAND filesystem, writes the
login credentials and checks the result:

| Current SD password | NAND password |
|---|---|
| A valid changed password hash | The same changed password hash |
| The default password | The default password, with a warning |
| Locked, with at least one valid SSH key | Locked; the transferred SSH keys provide access |
| Locked, with no valid SSH key | The default password, with a warning |
| Empty, missing, unreadable or corrupt shadow file | The default password, with a warning |

Installed keys and new valid SD keys are merged into NAND
`/etc/dropbear/authorized_keys` in every case. A missing or corrupt NAND
`/etc/shadow` is recreated with the selected password. If the default password
hash file is missing or invalid, or the installed SSH keys cannot be read,
the installer stops before erasing NAND. If writing or verifying NAND
credentials fails, the installer reports failure; keep booting from SD.
A custom `--map` restore writes its payloads exactly as supplied and keeps
the credentials stored in those backup payloads.
Every default NAND installation also copies these files from the SD card's
`/boot` to the same paths in the NAND filesystem and verifies each copy:

- `/boot/mac-address.txt`: the miner's Ethernet MAC address.
- `/boot/mujina-tune.conf`: the saved autotuning profile.
- `/boot/mujina.env`: pool, worker, listener and other miner settings, including
  any pool credentials stored there.

`/boot/mujina.env` and `/boot/mujina-tune.conf` are stored on NAND with mode 600;
`/boot/mac-address.txt` uses mode 644. An absent source file is skipped.
A symbolic link or another non-regular source or destination file causes the
copy to fail. The installer does not copy SSH server configuration.
A custom `--map` restore does not transfer these files from SD.

The SSH NAND backup procedure is in [docs/nand-ssh-backup.md](docs/nand-ssh-backup.md).
The installer's dry run requires 4-bit ECC per 512 bytes on every affected
NAND partition, using the kernel's sysfs ECC settings. The `dmesg` kernel-log
checks are in the SSH NAND backup procedure
([docs/nand-ssh-backup.md](docs/nand-ssh-backup.md)) and in the manual check
after the first NAND boot, **not in `install-nand.sh`**. During the backup,
the procedure saves the kernel log before and after each run and stops on
ECC errors. See BUILD.md for how the root filesystem is written.

Before erasing NAND, collect the backup results package and wait for Auditor's
check-off. A separate internal-only restore-card image,
`mujina-s9-release-20261229-restore.img`, adds an empty 320 MiB partition to
Release 2026-12-29 for storing the backup used to restore NAND.

## Web UI and API

The web UI and API listen by default on all network
interfaces at `0.0.0.0:80`. Use `MUJINA_API_LISTEN=127.0.0.1:80` in
`/boot/mujina.env` and restart `mujina-minerd` for local-only access.
The combined security warning appears at every interactive login.
If the default-password check fails, the login also reports that the default
password could not be verified.

If `MUJINA_API_LISTEN` is empty, invalid, or misspelled, the init script uses
`127.0.0.1:80` and writes a warning to the system log and `/boot/mujina.log`.
The fallback overrides any other listener entries in the same file. If the
setting is absent entirely, the default remains `0.0.0.0:80`.
Valid values are an IPv4 address or hostname, optionally followed by `:port`,
or a bracketed IPv6 address followed by `:port`. Ports must be from 1 to 65535.

## Release 2026-12-29 changes

- **Stratum V2 group channels:** The miner accepts jobs, previous block
  hashes and share targets sent to the group channel as well as to its own
  channel. The web UI shows an SV2 pool as connected as soon as its mining
  channel opens.
- **Pool URL display:** The Pool & Shares view shows only the scheme, host
  and port of the pool URL, with a small "key set" badge when the URL contains
  an authority key.
- **Pool authentication:** The miner logs `SV2 pool authority key verified`
  with a short fingerprint after a verified handshake, or logs that the
  connection is unauthenticated when no key is configured. SV2 connection
  logs, the init log and diagnostic configuration logs omit authority keys.
- **Startup work:** The miner logs a warning when a startup `SetNewPrevHash`
  names a different job from the one it activates.
- **Pool disconnection:** The dashboard now shows a disconnected Stratum V1
  pool even after shares were submitted. Stratum V1 and V2 reconnect
  automatically; see README.md for detection and reconnection times.
- **NAND settings:** Default NAND installation carries over the SD card's
  MAC address, tuning profile and miner settings.
- **Backup results:** The SSH backup procedure can append another results
  report without overwriting earlier reports.

- **Credential logging and boot settings:** Miner, API, init and boot logs hide
  credentials embedded in Stratum V1 pool URLs and pool passwords. SD boots
  mount `/boot` so that only root can read its files.
- **SV2 errors and fallback:** Authority verification failures have a separate
  log message from timeouts and other connection errors. After an authority
  failure, an unauthenticated fallback requires `MUJINA_ALLOW_UNAUTH_FALLBACK=1`.

Braiins worker names are case-sensitive: `MyWorker` and `myworker` are different
names. Enter the worker name exactly as it is registered with the pool.

The release identifies itself in `/etc/mujina-release`, the login banners,
`/etc/openwrt_release` and `/etc/os-release`.

Release 2026-12-29 uses mujina source commit `8c531fcbff2c56d5bd40f1e7d89ab5b1162a6cd3`.
`mujina-minerd` SHA-256: `625f60ee89e1eeacb4662e5598449d5b753eeaf68f1ae6dc7ba22486e3b6be13`.

| FPGA file | SHA-256 |
|---|---|
| Packed `system.bit.gz` | `bd1206a9fcb1258bcbec9b79271f17471fafedb96a449d60bce9bbe6e8fdcfef` |
| Unpacked `system.bit` | `08e62eac5ebd143a1ce780666ad7ca5a8d9acee38d9c4a9532dd3e5e44138d00` |

## SSH port forwarding

Dropbear starts with `-j` and `-k` on both SD and NAND boots, in normal and failsafe
mode. `-j` disables local port forwarding. `-k` disables remote port forwarding, including reverse Unix-domain
socket forwarding, and mitigates CVE-2026-159627. That vulnerability requires
an authenticated user, and no fixed upstream Dropbear release was found on
2026-12-29. Password login on the serial console and over SSH remains enabled
by default, as does SSH public-key login.

## Kernel features and BusyBox fixes

The Antminer S9 kernel has Multipath TCP, IPv4 and IPv6 multicast routing, IPsec/XFRM and USB support disabled. USB devices, including USB sticks, do not work with this image. Use the microSD card or onboard NAND to install or restore the image, and the onboard Ethernet port for networking. BusyBox 1.38.0 includes backported fixes for CVE-2026-38752, CVE-2026-38753, CVE-2026-38754 and CVE-2026-38755 from Debian busybox 1:1.38.0-3. IPsec/XFRM was already disabled in the preceding build and remains disabled.

The Debian patches are in `contrib/antminer-s9/image/openwrt/patches-busybox/`.

## Image contents and build settings

The kernel is compiled consistently with OpenWrt's `-fno-caller-saves` flag
and records a neutral build identity. The image retains the five static NAND
tools installed by the packaging step. OpenWrt's additional `nand-utils` and
`ubi-utils` packages are omitted because installation, backup and recovery do
not use the extra tools, and `ubihealthd` is not installed or started.
The build does not add a randomly generated package key; the official OpenWrt
keyring remains installed.

## Known limitations

The web UI/API has no login yet; one is planned for a future release.

## Verify downloads

The release signing key is RealBusinessCat's Ed25519 public key, supplied as
`mujina-s9-release-signing-key.asc` in the distribution files. Its fingerprint is:

```text
4DCE53B1F3E884F5EB74697B13249B8E42580A9D
```

`SHA256SUMS.asc` will be added after signing. After downloading the release
files, import the key and check its fingerprint:

```sh
gpg --import mujina-s9-release-signing-key.asc
gpg --fingerprint 4DCE53B1F3E884F5EB74697B13249B8E42580A9D
```

Continue only if the fingerprint shown is exactly
`4DCE53B1F3E884F5EB74697B13249B8E42580A9D`. Then verify the signature and the files:

```sh
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum -c SHA256SUMS
```

Do not use the files unless GPG reports a good signature from this key and
every file passes the checksum check.

## No warranty

Mujina S9 is distributed under GPL-3.0-or-later. See LICENSE and NOTICE.

```text
  15. Disclaimer of Warranty.

  THERE IS NO WARRANTY FOR THE PROGRAM, TO THE EXTENT PERMITTED BY
APPLICABLE LAW.  EXCEPT WHEN OTHERWISE STATED IN WRITING THE COPYRIGHT
HOLDERS AND/OR OTHER PARTIES PROVIDE THE PROGRAM "AS IS" WITHOUT WARRANTY
OF ANY KIND, EITHER EXPRESSED OR IMPLIED, INCLUDING, BUT NOT LIMITED TO,
THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR
PURPOSE.  THE ENTIRE RISK AS TO THE QUALITY AND PERFORMANCE OF THE PROGRAM
IS WITH YOU.  SHOULD THE PROGRAM PROVE DEFECTIVE, YOU ASSUME THE COST OF
ALL NECESSARY SERVICING, REPAIR OR CORRECTION.

  16. Limitation of Liability.

  IN NO EVENT UNLESS REQUIRED BY APPLICABLE LAW OR AGREED TO IN WRITING
WILL ANY COPYRIGHT HOLDER, OR ANY OTHER PARTY WHO MODIFIES AND/OR CONVEYS
THE PROGRAM AS PERMITTED ABOVE, BE LIABLE TO YOU FOR DAMAGES, INCLUDING ANY
GENERAL, SPECIAL, INCIDENTAL OR CONSEQUENTIAL DAMAGES ARISING OUT OF THE
USE OR INABILITY TO USE THE PROGRAM (INCLUDING BUT NOT LIMITED TO LOSS OF
DATA OR DATA BEING RENDERED INACCURATE OR LOSSES SUSTAINED BY YOU OR THIRD
PARTIES OR A FAILURE OF THE PROGRAM TO OPERATE WITH ANY OTHER PROGRAMS),
EVEN IF SUCH HOLDER OR OTHER PARTY HAS BEEN ADVISED OF THE POSSIBILITY OF
SUCH DAMAGES.
```
