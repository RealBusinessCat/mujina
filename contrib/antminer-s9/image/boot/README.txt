Mujina for Antminer S9 - SD card
================================

Files you may edit on this partition:
  mujina.env        Pool URL, worker and miner settings (start here).
  authorized_keys   Optional: put your SSH public key(s) here to log in
                    without a password (copied to the miner at boot).
  mac-address.txt   Created on first boot: the miner's Ethernet MAC
                    address. Edit it to use a different address.

Files the miner writes here (read them on your computer):
  boot.log          Network, hardware and kernel diagnostics from the
                    last boot (written at boot, ~20 s and ~90 s later).
  boot-prev.log     The same for the boot before.
  mujina.log        Mujina miner output.

Do not edit: boot.bin, u-boot.img, uEnv.txt, fit.itb, system.bit.gz

Login: ssh root@mujina-s9 (or the IP your router shows), password: mujina
Change it after the first login with: passwd

Booting from this card needs jumper JP4 (next to the SD slot) moved to
the SD position. Move it back and remove the card to boot the miner's
original firmware from NAND again; this card never writes to NAND.
