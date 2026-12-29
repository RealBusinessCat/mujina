# mujina-miner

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

## SSH remote forwarding

Dropbear (the SSH server) runs with `-j` and `-k` on SD and NAND boots, in normal and failsafe mode, which turns off local and remote port forwarding. This mitigates CVE-2026-159627 (medium severity; needs an authenticated login). No upstream fix was available when this was released.

The Antminer S9 kernel has Multipath TCP, IPv4 and IPv6 multicast routing, IPsec/XFRM and USB support disabled. USB devices, including USB sticks, do not work with this image. Use the microSD card or onboard NAND to install or restore the image, and the onboard Ethernet port for networking. BusyBox 1.38.0 includes backported fixes for CVE-2026-38752, CVE-2026-38753, CVE-2026-38754 and CVE-2026-38755 from Debian busybox 1:1.38.0-3.

Open-source Bitcoin mining firmware.

> **Unofficial fork.** This repository, RealBusinessCat/mujina, is a
> fork of [256foundation/mujina](https://github.com/256foundation/mujina),
> modified from 2026-12-17 onward to add experimental Antminer S9
> support (see [docs/antminer-s9.md](docs/antminer-s9.md)) and the other
> changes listed in its git history. It is not an official 256
> Foundation release, and it is not affiliated with or endorsed by the
> 256 Foundation, Bitmain or Braiins.

![Mujina S9 dashboard showing Hashing with all three hashboards on: total hashrate, estimated power, estimated efficiency, uptime, autotuner locked, pool and shares, the J6, J7 and J8 hashboard rows, cooling, best share and blocks, and the chip health matrix](docs/images/dashboard.png)

*The Mujina dashboard on one Antminer S9i running the final build c6507db,
captured Dec 24, 2026, 11:35 PM ET. Power and efficiency are the page's own
estimates from its power model, not wall-meter readings. Pool addresses,
worker names, the power price and the cost are hidden.*

## Why Mujina

You bought the hardware, but someone else controls the software. Whether
you have thousands of machines in a data center or one in your basement,
the firmware running them is closed. It comes from the manufacturer or a
third-party vendor, and you can't read it, audit it, or change it.

Mujina is here to change that: one open-source codebase to run any
hashboard from any vendor on any control board, written by hardware
engineers, protocol authors, and mining operators from across the industry.
Read every line, modify it without permission, control it through a
documented API, and pay no dev fee. Own your firmware.

## Current Status

Mujina is under active development. Today's supported hardware is a
starting point:

**Working now**

- **[Bitaxe Gamma](mujina-miner/src/board/bitaxe_gamma.md)** (single
  BM1370 ASIC): an open-source single-chip miner. Good for developers
  and advanced users who want to run Mujina on real hardware today.
- **CPU backend**: software SHA-256 hashing, no hardware required.
  Useful for exercising Mujina itself, testing pool and other server
  software against a working miner client, and teaching the full mining
  pipeline. See [CPU Mining](docs/cpu-mining.md).

**Landing now**

- **[EmberOne00](https://github.com/256foundation/emberone00-pcb)**
  (twelve BM1362 ASICs): a sister project from the 256 Foundation. An
  open-source hashboard designed to be driven by open firmware.

**Near-term targets**

- Installable images for the Antminer S19 series
- The 256 Foundation's forthcoming
  [Libreboard](https://github.com/256foundation/libreboard) control
  board
- Broader support for commercial mining machines

**Experimental**

- **[Antminer S9](docs/antminer-s9.md)** (BM1387 hashboards on the S9
  control board): bring-up, verified hashing on all three hashboards,
  fan and thermal control, a two-stage autotuner, a built-in status web
  UI, a fallback pool and Stratum V2. Start with the
  [overview](docs/antminer-s9-overview.md); see
  [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md) for model compatibility
  and [the results](docs/antminer-s9-results.md) for measurements.

APIs are still moving and parts of the docs lag the code.

## Antminer S9 first login

See [Security](#security) for the security warning.

Log in as `root` with the password `root` on the serial console or over SSH,
then run `passwd`. The security warning appears at every interactive login, even after the
password is changed. Failsafe mode requires the same login.

Optionally, before first boot, copy your public key to `authorized_keys`
at the top of the SD card's FAT boot partition. The miner imports valid
Ed25519, RSA (2048 bits or more) and ECDSA keys. Invalid keys are ignored
and logged without their contents. Installing to NAND carries over a changed
password hash and any SSH keys; if neither exists, NAND uses the same default.

On every boot, the miner adds valid SD keys to
`/etc/dropbear/authorized_keys` and keeps all existing keys, including those
added later over SSH. To remove a key, edit the miner's
`/etc/dropbear/authorized_keys`, not the SD file. Deleting it only from SD does
not revoke it; remove it from SD as well so that the next boot does not add it again.

See [BUILD.md](BUILD.md#first-access) and [RELEASE-NOTES.md](RELEASE-NOTES.md).

## Pool connection liveness and reconnection

A pool connection can stop passing traffic without closing the TCP socket.
The miner detects this using the following timers:

| Protocol | Detection of a silent pool |
|---|---|
| Stratum V1 | 120 seconds without a usable job. Accepted shares and other messages do not restart this timer. |
| Stratum V2, after work | 300 seconds without a new job or an accepted share. Either one restarts this timer. |
| Stratum V2, before any work | Detection takes longer than 5 minutes: 600 seconds without any message from the pool. Any received message restarts this timer. |

Sending shares does not restart either SV2 timer.
When the timer expires, the miner clears the old work and the dashboard badge
shows the pool as disconnected, even if shares were submitted earlier.
The web UI refreshes every 5 seconds. The miner then reconnects automatically.

- **Stratum V2 reconnect delay:** 1, 2, 4, 8, 16, 32, then 60 seconds, with no
  jitter. Each TCP connection attempt and each Noise handshake can take up to
  10 seconds.
- **Stratum V1 reconnect delay:** nominal 1, 2, 4, 8, 16, 32, then 60 seconds.
  Each actual delay is randomized to between half and all of that value.
  The initial TCP connection has no application-level timeout; Linux determines
  when it fails. Configure, subscribe and authorize each wait up to 30 seconds
  for a reply.
- Both protocols reset the reconnect delay after a connection that lasted at
  least 60 seconds.

If the outage has ended, the first automatic reconnect after an established
connection normally starts within 1 second after detection. While the outage
continues, repeated failed attempts increase the delay. An established
connection can also end sooner if Linux reports a connection error.

## SV2 pool authentication

After verifying the pool's authority key during the Noise handshake, the miner
logs `SV2 pool authority key verified` with a 12-character SHA-256 fingerprint
of the key. If no authority key is configured, it logs that the connection is
unauthenticated. A key with an invalid checksum stops pool startup; a different
valid key fails the handshake. In either case the miner does not open a mining
channel. The miner logs `SV2 pool authority verification failed` only when the
pool's certificate or encrypted handshake fails authentication. Timeouts,
connection resets, closed connections and invalid handshake replies have their
own log messages.

## NAND installation settings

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

## Web UI listener validation

If `MUJINA_API_LISTEN` is empty, invalid, or misspelled, the init script uses
`127.0.0.1:80` and writes a warning to the system log and `/boot/mujina.log`.
The fallback overrides any other listener entries in the same file. If the
setting is absent entirely, the default remains `0.0.0.0:80`.
Valid values are an IPv4 address or hostname, optionally followed by `:port`,
or a bracketed IPv6 address followed by `:port`. Ports must be from 1 to 65535.

## Quick Start

Build Mujina and start it with no mining hardware. With no pool it
serves the API and web UI; add a pool URL and worker to watch the CPU
backend hash end to end.
On Debian or Ubuntu:

```bash
git clone https://github.com/RealBusinessCat/mujina.git
cd mujina
sudo apt-get install libudev-dev libssl-dev
MUJINA_CPUMINER_THREADS=1 MUJINA_CPUMINER_DUTY=50 MUJINA_USB_DISABLE=1 \
  cargo run --bin mujina-minerd
```

This example sets no pool, so the daemon stays idle in the "Awaiting
pool setup" state and serves only the API and web UI. To make the CPU
backend hash, also set a pool URL and worker as shown under
[Connecting to a job source](#connecting-to-a-job-source). When you're
ready to mine for real, continue below.

## Build Requirements

Mujina builds with the current stable
[Rust toolchain](https://rustup.rs). Install the additional packages
below for your platform.

### Linux

On Debian or Ubuntu:

```bash
sudo apt-get install libudev-dev libssl-dev
```

Other distributions need their equivalents of the udev and openssl
development packages.

### macOS

macOS is supported. Install Xcode Command Line Tools alongside the Rust
toolchain. A build failure on `openssl-sys` usually means the build
can't find openssl; see the
[openssl crate's macOS notes](https://docs.rs/openssl/latest/openssl/#automatic)
for the supported installation and environment options.

## Building

mujina-miner is a cargo workspace. Build and test it the usual way:

```bash
cargo build
cargo test
```

The workspace contains several binaries: `mujina-minerd` (the daemon),
`mujina-cli`, and others. Running requires picking one:

```bash
cargo run --bin mujina-minerd
```

If you'll be working in the repo regularly, install
[just](https://github.com/casey/just) (`cargo install just`) for
shorter aliases that avoid retyping the `--bin` flag:

```bash
just run        # same as cargo run --bin mujina-minerd
just test       # same as cargo test
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for development prerequisites
and `just checks`. Examples in the rest of this README use plain cargo
so they work without `just` installed.

## Image contents and build settings

The kernel is compiled consistently with OpenWrt's `-fno-caller-saves` flag
and records a neutral build identity. The image retains the five static NAND
tools installed by the packaging step. OpenWrt's additional `nand-utils` and
`ubi-utils` packages are omitted because installation, backup and recovery do
not use the extra tools, and `ubihealthd` is not installed or started.
The build does not add a randomly generated package key; the official OpenWrt
keyring remains installed.

## Running

Mujina is currently configured through environment variables.
Persistent configuration via the REST API and CLI will follow as those
interfaces mature.

### Connecting to a job source

Point Mujina at a Stratum V1 or V2 mining pool:

```bash
MUJINA_POOL_URL="stratum+tcp://pool.example.com:3333" \
MUJINA_POOL_USER="your-address.worker" \
cargo run --bin mujina-minerd
```

Both `MUJINA_POOL_URL` and `MUJINA_POOL_USER` are required; without
either, the daemon stays idle in the "Awaiting pool setup" state.
`MUJINA_POOL_PASS` defaults to `x`.

Braiins worker names are case-sensitive: `MyWorker` and `myworker` are different
names. Enter the worker name exactly as it is registered with the pool.

### Without a pool

Without `MUJINA_POOL_URL` and `MUJINA_POOL_USER`, the daemon does not
hash. It stays idle in the "Awaiting pool setup" state and serves the
API and web UI, where a pool can be entered. To test the hashing
pipeline without a pool, set `MUJINA_DUMMY_SOURCE=1`: the daemon then
hashes fixed test jobs from a historical block and sends nothing to any
pool. It is ignored when a pool is configured.

### Controlling log output

The default filter emits Mujina log entries at info level and
third-party crates at warn. Two environment variables adjust it.
`MUJINA_LOG` filters Mujina's own modules, named exactly as the log
output shows them, and a bare level applies to Mujina as a whole.
`RUST_LOG` keeps its usual Rust meaning: a directive that names a
crate adds to the defaults, and a bare level takes full control of
the filter. `MUJINA_LOG` wins where the two overlap.

```bash
# Default: info for Mujina, warn for third-party crates
cargo run --bin mujina-minerd

# Trace all of Mujina, third-party crates stay at warn
MUJINA_LOG=trace cargo run --bin mujina-minerd

# Trace the Stratum v1 client, everything else unchanged
MUJINA_LOG=stratum_v1=trace cargo run --bin mujina-minerd

# Debug Stratum v1 and trace BM13xx at the same time
MUJINA_LOG=stratum_v1=debug,asic::bm13xx=trace \
  cargo run --bin mujina-minerd

# Trace a third-party crate, Mujina's defaults unchanged
RUST_LOG=nusb=trace cargo run --bin mujina-minerd
```

Debug shows logical stages and summaries: chip initialization, jobs
received from the pool, shares submitted. Trace adds step-by-step
execution detail: individual serial frames, I2C transactions, and USB
device events.

### Using the REST API

Mujina logs the API bind address at startup. The S9 image uses
`0.0.0.0:80` by default. When started directly, the daemon uses
`127.0.0.1:7785` unless `MUJINA_API_LISTEN` changes it:

```bash
# All interfaces, default port
MUJINA_API_LISTEN="0.0.0.0" cargo run --bin mujina-minerd

# All interfaces, custom port
MUJINA_API_LISTEN="0.0.0.0:9000" cargo run --bin mujina-minerd
```

See [REST API](docs/api.md) for endpoints and conventions. The
`/api/v0/` prefix signals the API is still in flux. Authentication
is on the roadmap.

## Known limitations

The web UI/API has no login yet; one is planned for a future release.

## Contributing

We welcome contributions! Whether you're fixing bugs, adding features,
improving documentation, or simply exploring the codebase to learn
about Bitcoin mining protocols and hardware, your involvement is
valued.

Please see our [Contribution Guide](CONTRIBUTING.md) for details on
how to get started. For user-oriented discussion and support, visit
the [Mujina forum](https://forum.256foundation.org/c/mujina/7). For
real-time chat, join our [Telegram group](https://t.me/the256foundation)---note
that Telegram is ephemeral; decisions and important context belong on
GitHub.

## Further Reading

### Design and operation

- [Architecture Overview](docs/architecture.md): system design and
  component interaction
- [REST API](docs/api.md): endpoints, conventions, and OpenAPI spec
- [CPU Mining](docs/cpu-mining.md): the CPU backend in detail
- [Container Image](docs/container.md): build and run Mujina as a
  container

### Protocols

- [BM13xx Chip Reference](mujina-miner/src/asic/bm13xx/REFERENCE.md):
  serial protocol, registers, and behavior of the BM13xx mining-chip
  family
- [Bitaxe-Raw Control Protocol](mujina-miner/src/mgmt_protocol/bitaxe_raw/PROTOCOL.md):
  management protocol for Bitaxe board peripherals

### Hardware

- [Bitaxe Gamma Board Guide](mujina-miner/src/board/bitaxe_gamma.md):
  board hardware, firmware flashing, and Mujina integration

### Contributor reference

- [Contribution Guide](CONTRIBUTING.md): process and requirements
- [Code Style Guide](CODE_STYLE.md): formatting and mechanical style
- [Coding Guidelines](CODING_GUIDELINES.md): design patterns and best
  practices

## Related Projects

- [Bitaxe](https://github.com/bitaxeorg): open-source Bitcoin mining
  hardware
- [rhapd-bitaxe-gamma](https://github.com/256foundation/rhapd-bitaxe-gamma):
  pass-through firmware for the Bitaxe Gamma required for use by
  Mujina; it replaces the deprecated bitaxe-raw
- [EmberOne00](https://github.com/256foundation/emberone00-pcb): 256
  Foundation's first open-source Bitcoin mining hashboard
- [Libreboard](https://github.com/256foundation/libreboard): 256
  Foundation's open-source mining control board

## License

This project is licensed under the GNU General Public License v3.0 or
later. See the [LICENSE](LICENSE) file for details.

In `contrib/antminer-s9/image/`, the OpenWrt, Linux and U-Boot patches, `openwrt.config`, `uEnv-mujina.txt` and `sysntpd` are GPL-2.0-only; see [`its README`](contrib/antminer-s9/image/README.md#files). The GPL version 2 text is in [`LICENSES/GPL-2.0`](LICENSES/GPL-2.0).

Some files keep the license of the project they come from:
`contrib/antminer-s9/openwrt-files/etc/init.d/sysntpd` is from OpenWrt
(GPL-2.0-only), and
`contrib/antminer-s9/u-boot/antminer-s9-nand-boot.patch` changes U-Boot
files under their own GPL-2.0 or GPL-2.0-or-later terms. Parts of the
Antminer S9 driver are adapted from GPL-3.0-or-later code by Braiins
Systems s.r.o.; see [Credits](docs/antminer-s9.md#credits).
