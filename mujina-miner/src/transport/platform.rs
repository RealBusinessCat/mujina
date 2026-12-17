//! Platform virtual transport.
//!
//! Describes boards that are part of the host itself rather than attached
//! over USB, such as the hashboards wired to a miner's own control board.
//! Like CPU miner devices, they are synthesized at startup from
//! environment configuration, and each names the
//! [`VirtualBoardDescriptor`](crate::board::VirtualBoardDescriptor) that
//! builds it.

/// Identifies a platform device.
///
/// The transport reports the same ID when a device connects and when
/// it disconnects.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeviceId(String);

impl DeviceId {
    /// Creates an ID from its text.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

/// Information about a platform device.
#[derive(Debug, Clone)]
pub struct PlatformDeviceInfo {
    /// Unique identifier for this device.
    pub device_id: DeviceId,

    /// Device type of the virtual board descriptor that handles it.
    pub device_type: &'static str,
}
