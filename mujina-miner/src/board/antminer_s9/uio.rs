// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! Access to the S9 FPGA register banks through Linux UIO.
//!
//! The S9 bitstream (Braiins `zynq-io-am1-s9` and its successors) exposes
//! every register window as its own UIO device. The device tree names
//! them `chain{N}-common`, `chain{N}-cmd-rx`, `chain{N}-work-rx` and
//! `chain{N}-work-tx` for the s9io core behind hashboard connector JN,
//! and `fan-control` for the fan controller. Each window is one 4 KiB
//! page, mapped here with `mmap` and accessed with volatile 32-bit loads
//! and stores.

use std::fs;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;

use anyhow::{Context, Result, anyhow, bail};
use rustix::fd::OwnedFd;
use rustix::fs::{Mode, OFlags};
use rustix::mm::{MapFlags, ProtFlags};

/// Default location of UIO devices in sysfs.
pub const SYSFS_UIO_ROOT: &str = "/sys/class/uio";

/// One UIO device as described by sysfs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UioDeviceInfo {
    /// Device number (the N in `/dev/uioN`).
    pub index: u32,
    /// Name from the device tree, e.g. `chain7-common`.
    pub name: String,
    /// Physical base address of mapping 0, if sysfs reports it.
    pub addr: Option<u64>,
    /// Size of mapping 0 in bytes.
    pub size: usize,
}

impl UioDeviceInfo {
    /// Path of the character device.
    pub fn dev_path(&self) -> PathBuf {
        PathBuf::from(format!("/dev/uio{}", self.index))
    }
}

fn parse_hex(s: &str) -> Option<u64> {
    let s = s.trim();
    let s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    u64::from_str_radix(s, 16).ok()
}

/// List the UIO devices under a sysfs root (normally [`SYSFS_UIO_ROOT`]).
///
/// Devices without a readable name or mapping 0 are skipped.
pub fn scan(root: &Path) -> Result<Vec<UioDeviceInfo>> {
    let entries = fs::read_dir(root).with_context(|| format!("cannot list {}", root.display()))?;
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(index) = file_name
            .to_str()
            .and_then(|n| n.strip_prefix("uio"))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        let Ok(name) = fs::read_to_string(dir.join("name")) else {
            continue;
        };
        let map0 = dir.join("maps").join("map0");
        let Some(size) = fs::read_to_string(map0.join("size"))
            .ok()
            .and_then(|s| parse_hex(&s))
        else {
            continue;
        };
        let addr = fs::read_to_string(map0.join("addr"))
            .ok()
            .and_then(|s| parse_hex(&s));
        devices.push(UioDeviceInfo {
            index,
            name: name.trim().to_string(),
            addr,
            size: size as usize,
        });
    }
    devices.sort_by_key(|d| d.index);
    Ok(devices)
}

/// Finds a device by its device tree name.
pub fn find<'a>(devices: &'a [UioDeviceInfo], name: &str) -> Option<&'a UioDeviceInfo> {
    devices.iter().find(|d| d.name == name)
}

/// Register windows of one s9io core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainWindow {
    Common,
    CmdRx,
    WorkRx,
    WorkTx,
}

impl ChainWindow {
    /// UIO device name of this window for hashboard connector `chain`.
    pub fn uio_name(self, chain: u8) -> String {
        let suffix = match self {
            Self::Common => "common",
            Self::CmdRx => "cmd-rx",
            Self::WorkRx => "work-rx",
            Self::WorkTx => "work-tx",
        };
        format!("chain{chain}-{suffix}")
    }
}

/// UIO name of the fan controller.
pub const FAN_CONTROL_UIO_NAME: &str = "fan-control";

/// A mapped register window.
pub struct Mmio {
    ptr: NonNull<u32>,
    len: usize,
    name: String,
    // Kept open for the lifetime of the mapping.
    _fd: OwnedFd,
}

// SAFETY: the mapping is plain device memory owned by this value; all
// accesses go through volatile reads and writes of aligned u32 words.
unsafe impl Send for Mmio {}

impl Mmio {
    /// Map mapping 0 of a UIO device.
    pub fn open(info: &UioDeviceInfo) -> Result<Self> {
        let path = info.dev_path();
        if info.size < 4 {
            bail!(
                "{} ({}) reports an empty mapping",
                info.name,
                path.display()
            );
        }
        let fd = rustix::fs::open(&path, OFlags::RDWR | OFlags::SYNC, Mode::empty())
            .with_context(|| format!("cannot open {} ({})", path.display(), info.name))?;
        // SAFETY: we request a fresh shared mapping of the device; UIO
        // mapping N lives at offset N * page size, and we use mapping 0.
        let ptr = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                info.size,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .with_context(|| format!("cannot mmap {} ({})", path.display(), info.name))?;
        let ptr = NonNull::new(ptr.cast::<u32>())
            .ok_or_else(|| anyhow!("mmap of {} returned null", info.name))?;
        Ok(Self {
            ptr,
            len: info.size,
            name: info.name.clone(),
            _fd: fd,
        })
    }

    /// Device tree name of the window.
    pub fn name(&self) -> &str {
        &self.name
    }

    fn check(&self, offset: usize) {
        assert!(
            offset.is_multiple_of(4) && offset + 4 <= self.len,
            "register offset {offset:#x} outside {} ({} bytes)",
            self.name,
            self.len
        );
    }

    /// Reads a 32-bit register.
    pub fn read(&self, offset: usize) -> u32 {
        self.check(offset);
        // SAFETY: offset is aligned and inside the mapping (checked above).
        unsafe { self.ptr.as_ptr().add(offset / 4).read_volatile() }
    }

    /// Writes a 32-bit register.
    pub fn write(&self, offset: usize, value: u32) {
        self.check(offset);
        // SAFETY: offset is aligned and inside the mapping (checked above).
        unsafe { self.ptr.as_ptr().add(offset / 4).write_volatile(value) }
    }

    /// Read-modify-write a 32-bit register.
    pub fn modify(&self, offset: usize, f: impl FnOnce(u32) -> u32) {
        let value = self.read(offset);
        self.write(offset, f(value));
    }
}

impl Drop for Mmio {
    fn drop(&mut self) {
        // SAFETY: ptr and len describe the mapping created in open().
        unsafe {
            let _ = rustix::mm::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_dev(root: &Path, index: u32, name: &str, addr: &str, size: &str) {
        let dir = root.join(format!("uio{index}"));
        fs::create_dir_all(dir.join("maps/map0")).unwrap();
        fs::write(dir.join("name"), format!("{name}\n")).unwrap();
        fs::write(dir.join("maps/map0/addr"), format!("{addr}\n")).unwrap();
        fs::write(dir.join("maps/map0/size"), format!("{size}\n")).unwrap();
    }

    #[test]
    fn scan_finds_chain_windows() {
        let root = std::env::temp_dir().join(format!("mujina-uio-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        add_dev(&root, 0, "fan-control", "0x42800000", "0x00001000");
        add_dev(&root, 5, "chain7-common", "0x43c10000", "0x00001000");
        add_dev(&root, 6, "chain7-cmd-rx", "0x43c11000", "0x00001000");
        add_dev(&root, 13, "miner-glitch-monitor", "0x43d00000", "0x1000");
        // Not a UIO entry.
        fs::create_dir_all(root.join("other")).unwrap();

        let devs = scan(&root).unwrap();
        assert_eq!(devs.len(), 4);
        assert_eq!(devs[0].index, 0);
        assert_eq!(devs[3].index, 13);

        let fan = find(&devs, FAN_CONTROL_UIO_NAME).unwrap();
        assert_eq!(fan.addr, Some(0x4280_0000));
        assert_eq!(fan.size, 0x1000);
        assert_eq!(fan.dev_path(), PathBuf::from("/dev/uio0"));

        let common = find(&devs, &ChainWindow::Common.uio_name(7)).unwrap();
        assert_eq!(common.index, 5);
        assert_eq!(common.addr, Some(0x43c1_0000));
        assert!(find(&devs, &ChainWindow::WorkTx.uio_name(7)).is_none());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn window_names() {
        assert_eq!(ChainWindow::Common.uio_name(6), "chain6-common");
        assert_eq!(ChainWindow::CmdRx.uio_name(7), "chain7-cmd-rx");
        assert_eq!(ChainWindow::WorkRx.uio_name(8), "chain8-work-rx");
        assert_eq!(ChainWindow::WorkTx.uio_name(8), "chain8-work-tx");
    }

    #[test]
    fn hex_parsing() {
        assert_eq!(parse_hex("0x1000\n"), Some(0x1000));
        assert_eq!(parse_hex("43c10000"), Some(0x43c1_0000));
        assert_eq!(parse_hex("zz"), None);
    }
}
