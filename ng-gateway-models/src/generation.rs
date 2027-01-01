//! Strictly monotonic, overflow-checked runtime generations.
//!
//! Each generation domain has its own distinct `Copy` newtype so configuration
//! activations, transport sessions, negotiated protocol capabilities, compiled
//! routes, authorization policies, and repair watermarks can never be confused.

use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    num::{NonZeroU64, TryFromIntError},
};

macro_rules! define_generation {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(transparent)]
        pub struct $name(NonZeroU64);

        impl $name {
            /// Return the initial nonzero generation (`1`).
            pub const fn initial() -> Self {
                Self(NonZeroU64::MIN)
            }

            /// Construct a generation from a raw nonzero integer.
            pub const fn from_raw(raw: u64) -> Option<Self> {
                match NonZeroU64::new(raw) {
                    Some(value) => Some(Self(value)),
                    None => None,
                }
            }

            /// Return the underlying nonzero raw value.
            pub const fn get(self) -> u64 {
                self.0.get()
            }

            /// Advance strictly by one, returning `None` on overflow to enforce fail-closed rejection.
            pub const fn checked_next(self) -> Option<Self> {
                match self.0.checked_add(1) {
                    Some(next) => Some(Self(next)),
                    None => None,
                }
            }
        }

        impl Display for $name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
                write!(formatter, "{}", self.0)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                let raw: u64 = text.parse().map_err(Error::custom)?;
                if text != raw.to_string() {
                    return Err(Error::custom("generation must be canonical decimal text"));
                }
                Self::from_raw(raw)
                    .ok_or_else(|| Error::custom("generation must be nonzero"))
            }
        }
    };
}

define_generation!(
    /// Monotonic configuration activation generation spanning topology, slots, plans, and routes.
    ActivationGeneration
);

define_generation!(
    /// Monotonic transport session generation within one channel or sink runtime instance.
    SessionGeneration
);

define_generation!(
    /// Monotonic capability revision emitted whenever negotiated protocol limits change.
    CapabilityVersion
);

define_generation!(
    /// Monotonic compiled northward routing generation.
    RouteGeneration
);

define_generation!(
    /// Monotonic authorization policy generation used to fence streams and shared caches.
    PolicyGeneration
);

define_generation!(
    /// Monotonic per-sink or per-connection repair generation.
    RepairGeneration
);

define_generation!(
    /// One host-issued channel configuration, retained across a read-only extension.
    ConfigEpoch
);

define_generation!(
    /// One physical connection attempt within one channel configuration.
    SessionEpoch
);

impl TryFrom<i64> for PolicyGeneration {
    type Error = TryFromIntError;

    fn try_from(revision: i64) -> Result<Self, Self::Error> {
        Ok(Self(NonZeroU64::try_from(u64::try_from(revision)?)?))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActivationGeneration, CapabilityVersion, PolicyGeneration, RepairGeneration,
        RouteGeneration, SessionGeneration,
    };

    #[test]
    fn checked_advance_fails_closed_at_max() {
        let initial = ActivationGeneration::initial();
        assert_eq!(initial.get(), 1);
        assert_eq!(
            initial.checked_next().map(ActivationGeneration::get),
            Some(2)
        );
        assert!(ActivationGeneration::from_raw(0).is_none());
        let max = ActivationGeneration::from_raw(u64::MAX);
        assert!(max.is_some());
        assert!(max.and_then(ActivationGeneration::checked_next).is_none());
    }

    #[test]
    fn decimal_wire_round_trip_rejects_zero_and_leading_zero() {
        let generation = RouteGeneration::from_raw(42);
        let Some(generation) = generation else {
            panic!("valid route generation");
        };
        let encoded = serde_json::to_string(&generation);
        assert_eq!(encoded.ok().as_deref(), Some("\"42\""));
        let decoded: Result<RouteGeneration, _> = serde_json::from_str("\"42\"");
        assert_eq!(decoded.ok(), Some(generation));
        assert!(serde_json::from_str::<RouteGeneration>("\"0\"").is_err());
        assert!(serde_json::from_str::<RouteGeneration>("\"042\"").is_err());
        assert!(serde_json::from_str::<RouteGeneration>("42").is_err());

        assert_eq!(SessionGeneration::initial().get(), 1);
        assert_eq!(CapabilityVersion::initial().get(), 1);
        assert_eq!(PolicyGeneration::initial().get(), 1);
        assert_eq!(RepairGeneration::initial().get(), 1);
    }
}
