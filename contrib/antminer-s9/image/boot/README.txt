Mujina S9 Release 2026-12-29 for Antminer S9 - SD card
========================================

SECURITY
--------
SECURITY WARNING: By default this image accepts logins as root with the password "root" on the console and over SSH, and its web UI and API listen on your whole local network (port 80) with no login. Anyone who can reach this miner on your network can take full control of it, change its pool and payout settings, and change voltage, frequency and fan settings, which can damage the hardware. Use it only on a network you trust, never expose it to the internet, change the root password right away with `passwd`, and see the section "Make the web UI local-only" to make the web UI and API local-only. Provided under GPL-3.0-or-later with NO WARRANTY.

Change the root password
Log in on the serial console or with ssh root@<miner-ip>, run passwd,
and enter the new password twice.

Make the web UI local-only
By default the web UI and API listen on 0.0.0.0:80.
Edit /boot/mujina.env on the miner (or mujina.env on this SD partition),
and add the following line, replacing any existing MUJINA_API_LISTEN line:
MUJINA_API_LISTEN=127.0.0.1:80
Then run /etc/init.d/mujina-minerd restart.
To allow network access again, set MUJINA_API_LISTEN=0.0.0.0:80 or remove
the line, and restart the same service.
The image runs no firewall.

SSH REMOTE FORWARDING
---------------------
Dropbear (the SSH server) runs with -j and -k on SD and NAND boots, in normal and failsafe mode, which turns off local and remote port forwarding. This mitigates CVE-2026-159627 (medium severity; needs an authenticated login). No upstream fix was available when this was released.

The Antminer S9 kernel has Multipath TCP, IPv4 and IPv6 multicast routing, IPsec/XFRM and USB support disabled. USB devices, including USB sticks, do not work with this image. Use the microSD card or onboard NAND to install or restore the image, and the onboard Ethernet port for networking. BusyBox 1.38.0 includes backported fixes for CVE-2026-38752, CVE-2026-38753, CVE-2026-38754 and CVE-2026-38755 from Debian busybox 1:1.38.0-3.

Files you may edit on this partition:
  mujina.env        Pool URL, worker and miner settings (start here).
  authorized_keys   Optional way to set up SSH: put your SSH public key(s)
                    here before first boot. Valid Ed25519, RSA (2048+ bits)
                    and ECDSA keys are imported; invalid keys are ignored.
                    Every boot adds new keys to /etc/dropbear/authorized_keys
                    and keeps existing keys, including keys added over SSH.
                    To remove a key, edit the miner's
                    /etc/dropbear/authorized_keys, not this SD file. Deleting
                    it only here does not revoke it. Remove it here too, or
                    the next boot will add it again.
  mac-address.txt   Created on first boot: the miner's Ethernet MAC
                    address. Edit it to use a different address.

Files the miner writes here (read them on your computer):
  boot.log          Network, hardware and kernel diagnostics from the
                    last boot (written at boot, ~20 s and ~90 s later).
                    boot.log and mujina.log show your pool user and
                    network addresses; check before sharing.
  boot-prev.log     The same for the boot before.
  mujina.log        Mujina miner output.

Do not edit: boot.bin, u-boot.img, uEnv.txt, fit.itb

system.bit.gz is the FPGA bitstream. If it is missing, the miner program
does not start; copy it to this partition.

Log in with ssh root@mujina-s9 (or the IP your router shows), or use the
serial console. SSH keys remain supported.

Booting from this card needs jumper JP4 (next to the SD slot) moved to
the SD position. NAND is changed only if you run install-nand.sh.
A default NAND install erases all saved settings on NAND.
