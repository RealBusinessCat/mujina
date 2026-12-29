Mujina for Antminer S9 - SD card
================================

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

SECURITY WARNING: This image ships with the default root password "root", enabled on the console and over SSH. Anyone who can reach the miner on your network can log in and take full control until you change it. Change it immediately with `passwd`, or disable password login and use the SD-card SSH key import. Never expose this miner directly to the internet.

Log in with ssh root@mujina-s9 (or the IP your router shows), or use the
serial console. SSH keys remain supported.
The API binds to localhost (127.0.0.1) by default. Exposing it to the network is the user's choice.
The web UI listens only on 127.0.0.1:80. Access it through an SSH tunnel:
  ssh -L 8080:127.0.0.1:80 root@mujina-s9
then open http://127.0.0.1:8080. To expose it to a trusted LAN, set
MUJINA_API_LISTEN=0.0.0.0:80 in mujina.env and reboot. It has no login.
The image runs no firewall.

Booting from this card needs jumper JP4 (next to the SD slot) moved to
the SD position. NAND is changed only if you run install-nand.sh.
A default NAND install erases all saved settings on NAND.
