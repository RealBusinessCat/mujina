# Antminer S9 helper files

| File | Purpose |
|------|---------|
| `mujina-minerd.init` | OpenWrt/BusyBox init script, installed as `/etc/init.d/mujina-minerd`. |
| `mujina-minerd.env.example` | Example configuration, installed as `/etc/mujina-minerd.env`. |
| `pin-mac.sh` | Deployer tool (run on your computer) that keeps an SD card's Ethernet MAC address when the card is re-flashed. |
| `pin-mac.test.sh` | Tests for `pin-mac.sh`: `sh contrib/antminer-s9/pin-mac.test.sh`. |

See [docs/antminer-s9.md](../../docs/antminer-s9.md) for installation and
for [keeping a MAC address across re-flashes](../../docs/antminer-s9.md#sd-card-mac-address).
