# Mujina S9 release notes: RC3

## Login changes

RC3 removes the first-boot setup page from RC2. The serial console and SSH
accept the default root password, and SSH key login remains available.

**SECURITY WARNING: This image ships with the default root password "root", enabled on the console and over SSH. Anyone who can reach the miner on your network can log in and take full control until you change it. Change it immediately with `passwd`, or disable password login and use the SD-card SSH key import. Never expose this miner directly to the internet.**

The API binds to localhost (127.0.0.1) by default. Exposing it to the network is the user's choice.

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
`mujina-s9-sdcard-rc3-restore.img`, adds an empty 320 MiB partition to RC3
for storing the backup used to restore NAND.

The source now checks the default-password warning by hashing the default
password with the salt of the current stored password. This change will be
included in the next image build; the delivered RC3 image is unchanged and
retains its earlier login-warning check.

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
