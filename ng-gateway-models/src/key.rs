//! Dense generational slot keys and fixed immutable point scopes.
//!
//! String point keys and database identifiers are resolved at configuration and
//! protocol ingress boundaries into fixed-size `PointKey` and `DeviceKey` values.

use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize};
use std::num::NonZeroU32;

#[derive(Deserialize)]
struct RawKey {
    slot: u32,
    generation: u32,
}

/// Dense generational handle identifying one configured point slot.
///
/// Reusing a freed slot strictly increments `generation`, preventing ABA hazards
/// across dirty queues, collection receipts, northward ACKs, and alarm frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[repr(C)]
pub struct PointKey {
    /// Zero-based dense slot index in the global point directory.
    pub slot: u32,
    /// Strictly monotonic nonzero incarnation of this slot.
    pub generation: u32,
}

impl<'de> Deserialize<'de> for PointKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawKey::deserialize(deserializer)?;
        Self::from_raw(raw.slot, raw.generation)
            .ok_or_else(|| DeserializeError::custom("point key generation must be nonzero"))
    }
}

impl PointKey {
    /// Construct a valid point key with a nonzero generation.
    pub const fn new(slot: u32, generation: NonZeroU32) -> Self {
        Self {
            slot,
            generation: generation.get(),
        }
    }

    /// Construct a point key from raw components, rejecting a zero generation.
    pub const fn from_raw(slot: u32, generation: u32) -> Option<Self> {
        match NonZeroU32::new(generation) {
            Some(valid) => Some(Self::new(slot, valid)),
            None => None,
        }
    }

    /// Return the zero-based slot index as `usize`.
    pub const fn slot_index(self) -> usize {
        self.slot as usize
    }

    /// Check whether the embedded generation is nonzero.
    pub const fn is_valid(self) -> bool {
        self.generation != 0
    }
}

/// Dense generational handle identifying one configured device slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[repr(C)]
pub struct DeviceKey {
    /// Zero-based dense slot index in the global device directory.
    pub slot: u32,
    /// Strictly monotonic nonzero incarnation of this slot.
    pub generation: u32,
}

impl<'de> Deserialize<'de> for DeviceKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawKey::deserialize(deserializer)?;
        Self::from_raw(raw.slot, raw.generation)
            .ok_or_else(|| DeserializeError::custom("device key generation must be nonzero"))
    }
}

impl DeviceKey {
    /// Construct a valid device key with a nonzero generation.
    pub const fn new(slot: u32, generation: NonZeroU32) -> Self {
        Self {
            slot,
            generation: generation.get(),
        }
    }

    /// Construct a device key from raw components, rejecting a zero generation.
    pub const fn from_raw(slot: u32, generation: u32) -> Option<Self> {
        match NonZeroU32::new(generation) {
            Some(valid) => Some(Self::new(slot, valid)),
            None => None,
        }
    }

    /// Return the zero-based slot index as `usize`.
    pub const fn slot_index(self) -> usize {
        self.slot as usize
    }

    /// Check whether the embedded generation is nonzero.
    pub const fn is_valid(self) -> bool {
        self.generation != 0
    }
}

/// Fixed namespace scope assigned to a point at configuration activation.
///
/// A point's scope never changes dynamically during sample ingestion; changing a
/// point's scope requires re-activation with a new generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum SnapshotScope {
    /// Time-series telemetry measurement.
    Telemetry = 0,
    /// Device-reported client attribute.
    ClientAttribute = 1,
    /// Shared attribute synchronized between gateway and platform.
    SharedAttribute = 2,
    /// Platform-owned server attribute.
    ServerAttribute = 3,
}

impl SnapshotScope {
    /// Total number of fixed scope buckets.
    pub const COUNT: usize = 4;

    /// All four scopes in canonical order.
    pub const ALL: [Self; Self::COUNT] = [
        Self::Telemetry,
        Self::ClientAttribute,
        Self::SharedAttribute,
        Self::ServerAttribute,
    ];

    /// Return the zero-based array index of this scope (`0..4`).
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Position in the telemetry (one group) or attribute (client, shared, server) envelope.
    pub const fn envelope_group(self) -> usize {
        match self {
            Self::Telemetry | Self::ClientAttribute => 0,
            Self::SharedAttribute => 1,
            Self::ServerAttribute => 2,
        }
    }

    /// Decode a fixed ABI discriminant into a scope.
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Telemetry),
            1 => Some(Self::ClientAttribute),
            2 => Some(Self::SharedAttribute),
            3 => Some(Self::ServerAttribute),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DeviceKey, PointKey, SnapshotScope};
    use std::mem::{align_of, size_of};

    #[test]
    fn keys_have_compact_eight_byte_layout() {
        assert_eq!(size_of::<PointKey>(), 8);
        assert_eq!(align_of::<PointKey>(), 4);
        assert_eq!(size_of::<DeviceKey>(), 8);
        assert_eq!(align_of::<DeviceKey>(), 4);
        assert!(PointKey::from_raw(3, 0).is_none());
        assert!(DeviceKey::from_raw(3, 0).is_none());
        let key = PointKey::from_raw(7, 2);
        assert_eq!(key.map(PointKey::slot_index), Some(7));
        assert_eq!(key.map(PointKey::is_valid), Some(true));

        assert!(serde_json::from_str::<PointKey>(r#"{"slot":3,"generation":0}"#).is_err());
        assert!(serde_json::from_str::<DeviceKey>(r#"{"slot":3,"generation":0}"#).is_err());
        assert_eq!(
            serde_json::from_str::<PointKey>(r#"{"slot":7,"generation":2}"#).ok(),
            PointKey::from_raw(7, 2)
        );
        assert_eq!(
            serde_json::from_str::<DeviceKey>(r#"{"slot":4,"generation":9}"#).ok(),
            DeviceKey::from_raw(4, 9)
        );
    }

    #[test]
    fn scope_round_trips_all_discriminants() {
        for (index, scope) in SnapshotScope::ALL.iter().copied().enumerate() {
            assert_eq!(scope.index(), index);
            assert_eq!(SnapshotScope::from_u8(scope as u8), Some(scope));
        }
        assert!(SnapshotScope::from_u8(4).is_none());
    }
}
