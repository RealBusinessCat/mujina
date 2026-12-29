# Board Support Module

This module contains board-specific implementations for various Bitcoin mining
hardware platforms. Each board implementation provides the necessary logic to
initialize, control, and communicate with specific mining hardware.

## Antminer S9 SSH remote forwarding

Dropbear (the SSH server) runs with `-j` and `-k` on SD and NAND boots, in normal and failsafe mode, which turns off local and remote port forwarding. This mitigates CVE-2026-159627 (medium severity; needs an authenticated login). No upstream fix was available when this was released.

The Antminer S9 kernel has Multipath TCP, IPv4 and IPv6 multicast routing, IPsec/XFRM and USB support disabled. USB devices, including USB sticks, do not work with this image. Use the microSD card or onboard NAND to install or restore the image, and the onboard Ethernet port for networking.

## Board Implementations

- [`bitaxe.rs`](bitaxe.rs) - Implementation for Bitaxe Gamma boards
  - See [Bitaxe Gamma Documentation](bitaxe_gamma.md) for detailed hardware
    information
- [`antminer_s9/`](antminer_s9/mod.rs) - Antminer S9 hashboards driven from
  the S9's own control board (experimental): bring-up, hashing, fan and
  thermal control, and the two-stage autotuner
  - See [Antminer S9 Documentation](../../../docs/antminer-s9.md)

## Board Trait

All board implementations must implement the `Board` trait defined in `mod.rs`,
which provides a common interface for:

- Hardware initialization and reset
- Chip discovery and enumeration  
- Mining job distribution
- Result collection
- Peripheral management (fans, temperature, power)
- Graceful shutdown

## Adding New Board Support

To add support for a new board:

1. Create a new implementation file (e.g., `myboard.rs`)
2. Implement the `Board` trait for your board type
3. Register the board with the inventory system using the appropriate VID/PID
4. Create documentation similar to `bitaxe_gamma.md` for your board
5. Add your board to the supported hardware list in the main README

## Common Patterns

Most mining boards share similar components:
- ASIC chips for hashing (BM13xx, BM17xx, etc.)
- Power management (voltage regulators, current monitoring)
- Thermal management (temperature sensors, fan controllers)
- Communication interfaces (UART, I2C, SPI)

The board implementations abstract these hardware-specific details behind the
common `Board` trait interface.