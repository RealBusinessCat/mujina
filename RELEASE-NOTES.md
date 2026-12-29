# Mujina S9 release notes: RC3d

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

## Login changes

RC3 removes the first-boot setup page from RC2. The serial console and SSH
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
The installer does not copy pool settings or SSH server configuration.

The SSH NAND backup procedure is in [docs/nand-ssh-backup.md](docs/nand-ssh-backup.md).
The installer's dry run requires 4-bit ECC per 512 bytes on every affected
NAND partition, using the kernel's sysfs ECC settings. The `dmesg` kernel-log
checks are in the SSH NAND backup procedure
([docs/nand-ssh-backup.md](docs/nand-ssh-backup.md)) and in the manual check
after the first NAND boot, **not in `install-nand.sh`**. During the backup,
the procedure saves the kernel log before and after each run and stops on
ECC errors. See BUILD.md for how the root filesystem is written.

Before erasing NAND, collect the backup results package and wait for Auditor's
check-off. A separate restore-card image,
`mujina-s9-sdcard-rc3b-restore.img`, adds an empty 320 MiB partition to RC3
for storing the backup used to restore NAND.

RC3b (`mujina-s9-sdcard-rc3b.img`) checks the default-password warning by
hashing the default password with the salt of the current stored password.
The earlier RC3 images retain their previous login-warning check.

## RC3c web UI and API

Starting with RC3c, the web UI and API listen by default on all network
interfaces at `0.0.0.0:80`. Use `MUJINA_API_LISTEN=127.0.0.1:80` in
`/boot/mujina.env` and restart `mujina-minerd` for local-only access.
The combined security warning appears at every interactive login.
If the default-password check fails, the login also reports that the default
password could not be verified.

RC3c images identify their release in `/etc/mujina-release`, the login banners,
`/etc/openwrt_release` and `/etc/os-release`. The restore-card image for RC3c is `mujina-s9-sdcard-rc3c-restore.img`.

## RC3d fixes

RC3d contains two fixes on top of RC3c:

- **Stratum V2 group channels:** The miner now accepts jobs, previous block
  hashes and share targets sent to the group channel as well as to its own
  channel. Previously, ignored group messages could leave the miner without
  work. The web UI also shows an SV2 pool as connected as soon as its mining
  channel opens.
- **Pool URL display:** The Pool & Shares view shows only the scheme, host
  and port of the pool URL, with a small "key set" badge when the URL contains
  an authority key. Long URLs are shortened with an ellipsis so they no longer
  overlap the Worker column. The tooltip also omits the key.

RC3d identifies its release in the same files as RC3c. Its restore-card image
is `mujina-s9-sdcard-rc3d-restore.img`. The guard, NAND installer, FPGA
bitstream, kernel and device tree are unchanged from RC3c.

RC3d uses mujina source commit `e4ee656e6cc1077f09a37bda2abda7146117da14`.
`mujina-minerd` SHA-256: `2b3d7312a736986f1e00b5639245fa48007f5b224b6a397fe65b7310b7180651`.

## Known limitations

The web UI/API has no login yet; one is planned for a future release.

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
