Mujina for Antminer S9 - SD card
================================

Files you may edit on this partition:
  mujina.env        Pool URL, worker and miner settings (start here).
  authorized_keys   Optional way to set up SSH: put your SSH public key(s)
                    here before first boot. Valid Ed25519, RSA (2048+ bits)
                    and ECDSA keys are imported; invalid keys are ignored.
                    A valid key skips or closes first-boot web setup.
  mac-address.txt   Created on first boot: the miner's Ethernet MAC
                    address. Edit it to use a different address.

Files the miner writes here (read them on your computer):
  setup-code.txt    One-time code for first-boot web setup, if needed.
                    Open http://<miner-ip>:8081/ within 30 minutes of boot
                    to set an SSH key and/or a local password (12+ characters).
                    This page uses unencrypted HTTP; use a trusted LAN.
                    The code is also printed on the serial console and is
                    removed when setup finishes or the page closes.
  boot.log          Network, hardware and kernel diagnostics from the
                    last boot (written at boot, ~20 s and ~90 s later).
                    boot.log and mujina.log show your pool user and
                    network addresses; check before sharing.
  boot-prev.log     The same for the boot before.
  mujina.log        Mujina miner output.

Do not edit: boot.bin, u-boot.img, uEnv.txt, fit.itb

system.bit.gz is the FPGA bitstream. If it is missing, the miner program
does not start; copy it to this partition.

Login: ssh root@mujina-s9 (or the IP your router shows), using your SSH key.
There is no default password, and password login over SSH is disabled.
The web UI listens only on 127.0.0.1:80. Access it through an SSH tunnel:
  ssh -L 8080:127.0.0.1:80 root@mujina-s9
then open http://127.0.0.1:8080. To expose it to a trusted LAN, set
MUJINA_API_LISTEN=0.0.0.0:80 in mujina.env and reboot. It has no login.
The image runs no firewall.

Booting from this card needs jumper JP4 (next to the SD slot) moved to
the SD position. NAND is changed only if you run install-nand.sh.
A default NAND install erases all saved settings on NAND.
