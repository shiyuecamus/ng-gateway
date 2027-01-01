//! Persistent IDs are distinct from protocol addresses, collection offsets and slot keys.
//!
//! ```compile_fail
//! use ng_gateway_models::identity::{ActionId, PointId};
//! fn point(_: PointId) {}
//! point(ActionId::try_from(7).unwrap());
//! ```
//! ```compile_fail
//! use ng_gateway_models::{identity::BindingRevision, generation::ConfigEpoch};
//! fn bind(_: BindingRevision) {}
//! bind(ConfigEpoch::initial());
//! ```
//!
//! ```compile_fail
//! use ng_gateway_models::identity::{ChannelId,DeviceId};
//! fn observe(_:ChannelId, _:DeviceId) {}
//! let channel=ChannelId::try_from(1).unwrap();
//! let device=DeviceId::try_from(2).unwrap();
//! observe(device,channel);
//! ```
//! ```compile_fail
//! use ng_gateway_models::identity::{BindingRevision,ConfigurationRevision};
//! fn grant(_:BindingRevision, _:ConfigurationRevision) {}
//! let binding=BindingRevision::try_from(1_u64).unwrap();
//! let configuration=ConfigurationRevision::try_from(2_u64).unwrap();
//! grant(configuration,binding);
//! ```
//! ```compile_fail
//! use ng_gateway_models::identity::{AppId,DeviceId};
//! fn deliver(_: AppId) {}
//! deliver(DeviceId::try_from(7).unwrap());
//! ```

use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    num::{NonZeroI32, NonZeroI64, TryFromIntError},
    str::FromStr,
    sync::Arc,
};
use uuid::{Error as UuidError, NonNilUuid, Uuid};

/// An application-owned, stable execution key. Reply correlation and transport
/// sequence numbers never participate in this identity.
///
/// ```compile_fail
/// use ng_gateway_models::identity::BusinessKey;
/// fn submit(_: BusinessKey) {}
/// let packet_id = 7_u16;
/// submit(packet_id);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct BusinessKey(Arc<str>);

/// The text must survive retries without normalization or lossy truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("business key must contain 1..=256 nonblank UTF-8 bytes without control characters")]
pub struct InvalidBusinessKey;

impl TryFrom<Arc<str>> for BusinessKey {
    type Error = InvalidBusinessKey;
    fn try_from(text: Arc<str>) -> Result<Self, Self::Error> {
        Self::required_backing(&text)?;
        Ok(Self(text))
    }
}
impl FromStr for BusinessKey {
    type Err = InvalidBusinessKey;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() > 256 {
            return Err(InvalidBusinessKey);
        }
        Self::try_from(Arc::<str>::from(value))
    }
}
impl AsRef<str> for BusinessKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}
impl Display for BusinessKey {
    fn fmt(&self, out: &mut Formatter<'_>) -> FmtResult {
        out.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for BusinessKey {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        String::deserialize(input)?
            .parse()
            .map_err(D::Error::custom)
    }
}
impl BusinessKey {
    /// Validate a borrowed wire value before reserving its overlapping shared allocation.
    pub fn required_backing(text: &str) -> Result<usize, InvalidBusinessKey> {
        if text.len() > 256 || text.trim().is_empty() || text.chars().any(char::is_control) {
            return Err(InvalidBusinessKey);
        }
        Ok(Self::layout(text.len()))
    }
    fn layout(length: usize) -> usize {
        (2 * size_of::<usize>() + length).next_multiple_of(align_of::<usize>())
    }
    /// Actual owned bytes of the shared text including the reference counters.
    pub fn backing(&self) -> usize {
        Self::layout(self.0.len())
    }
}

/// Durable control operation identity. Transport, cancellation and request UUIDs must
/// cross a checked boundary and cannot be substituted by implicit conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct OperationId(NonNilUuid);

impl TryFrom<Uuid> for OperationId {
    type Error = UuidError;
    fn try_from(raw: Uuid) -> Result<Self, Self::Error> {
        NonNilUuid::try_from(raw).map(Self)
    }
}
impl FromStr for OperationId {
    type Err = UuidError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::try_from(Uuid::parse_str(text)?)
    }
}
impl From<OperationId> for Uuid {
    fn from(value: OperationId) -> Self {
        value.0.get()
    }
}
impl Display for OperationId {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.0.get(), f)
    }
}

/// An operation fingerprint is always the complete 32-byte identity, independent of its display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected 64 lowercase hexadecimal digits")]
pub struct InvalidFingerprint;

macro_rules! fingerprint {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
        pub struct $name([u8;32]);
        impl From<[u8;32]> for $name {
            fn from(bytes:[u8;32]) -> Self {Self(bytes)}
        }
        impl FromStr for $name {
            type Err = InvalidFingerprint;
            fn from_str(text:&str) -> Result<Self,Self::Err> {
                if text.len()!=64 || text.bytes().any(|c| c.is_ascii_uppercase()) {return Err(InvalidFingerprint);}
                let mut bytes = [0u8;32];
                hex::decode_to_slice(text,&mut bytes).map_err(|_| InvalidFingerprint)?;
                Ok(Self(bytes))
            }
        }
        impl Display for $name {
            fn fmt(&self,output:&mut Formatter<'_>) -> FmtResult {
                let mut raw = [0u8;64];
                hex::encode_to_slice(self.0,&mut raw).map_err(|_| std::fmt::Error)?;
                output.write_str(std::str::from_utf8(&raw).map_err(|_| std::fmt::Error)?)
            }
        }
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer:S) -> Result<S::Ok,S::Error> {
                serializer.collect_str(self)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D:Deserializer<'de>>(input:D) -> Result<Self,D::Error> {
                struct Fingerprint;
                impl<'de> serde::de::Visitor<'de> for Fingerprint {
                    type Value = $name;
                    fn expecting(&self, output:&mut Formatter<'_>) -> FmtResult {
                        output.write_str("64 lowercase hexadecimal digits")
                    }
                    fn visit_str<E:Error>(self, value:&str) -> Result<Self::Value,E> {
                        value.parse().map_err(E::custom)
                    }
                }
                input.deserialize_str(Fingerprint)
            }
        }
    };
}
fingerprint!(
    /// Principal, scope, business key and canonical original client intent.
    IntentFingerprint
);
fingerprint!(
    /// The single retained driver completion evidence document.
    CompletionFingerprint
);

fingerprint!(
    /// Canonical installed channel, device and driver artifact for a physical route.
    RouteConfigurationFingerprint
);
fingerprint!(
    /// Original broker payload bytes before rendering or deserializing a control.
    MessageDigest
);

macro_rules! persistent_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "i32", into = "i32")]
        #[repr(transparent)]
        pub struct $name(NonZeroI32);

        impl TryFrom<i32> for $name {
            type Error = TryFromIntError;
            fn try_from(value: i32) -> Result<Self, Self::Error> {
                u32::try_from(value)?;
                NonZeroI32::try_from(value).map(Self)
            }
        }
        impl From<$name> for i32 {
            fn from(value: $name) -> Self { value.0.get() }
        }
        impl Display for $name {
            fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult { self.0.fmt(output) }
        }
    };
}
persistent_id!(
    /// A persisted communication channel.
    ChannelId
);
persistent_id!(
    /// A device in the configured inventory.
    DeviceId
);
persistent_id!(
    /// A persisted measurement or control point.
    PointId
);
persistent_id!(
    /// A configured command, independent of its command text.
    ActionId
);
persistent_id!(
    /// An installed northward application.
    AppId
);

macro_rules! revision {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(transparent)]
        pub struct $name(NonZeroI64);

        impl $name {
            /// Advance within the signed database column, refusing wraparound.
            pub fn checked_next(self) -> Option<Self> {
                self.0.get().checked_add(1).and_then(|n| Self::try_from(n).ok())
            }
        }
        impl TryFrom<i64> for $name {
            type Error = TryFromIntError;
            fn try_from(value: i64) -> Result<Self, Self::Error> {
                u64::try_from(value)?;
                NonZeroI64::try_from(value).map(Self)
            }
        }
        impl TryFrom<u64> for $name {
            type Error = TryFromIntError;
            fn try_from(value: u64) -> Result<Self, Self::Error> {
                Self::try_from(i64::try_from(value)?)
            }
        }
        impl From<$name> for i64 {
            fn from(value: $name) -> Self { value.0.get() }
        }
        impl From<$name> for u64 {
            fn from(value: $name) -> Self { value.0.get().cast_unsigned() }
        }
        impl Display for $name {
            fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult { self.0.fmt(output) }
        }
        impl FromStr for $name {
            type Err = &'static str;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                const INVALID: &str = "expected canonical positive decimal SQLite revision";
                if value.starts_with('0') || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(INVALID);
                }
                value.parse::<i64>().ok().and_then(|n| Self::try_from(n).ok()).ok_or(INVALID)
            }
        }
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)?.parse().map_err(Error::custom)
            }
        }
    };
}
revision!(
    /// The installed channel configuration, independent of its physical authority binding.
    ConfigurationRevision
);
revision!(
    /// Desired revision of a northward application.
    AppRevision
);
revision!(
    /// Independent engineering verification of one physical authority.
    AuthorityRevision
);
revision!(
    /// Confirmed revision of a physical authority binding.
    BindingRevision
);
revision!(
    /// Revision of the durable permission policy.
    PolicyRevision
);

revision!(
    /// Positive generation of the credential used by a human principal.
    CredentialGeneration
);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fingerprint_wire_is_canonical_and_inline() {
        let source = [0xab; 32];
        let text = "ab".repeat(32);
        assert_eq!(text.parse::<IntentFingerprint>(), Ok(source.into()));
        assert_eq!(CompletionFingerprint::from(source).to_string(), text);
        for invalid in [text.to_uppercase(), "a".repeat(63), "z".repeat(64)] {
            assert!(invalid.parse::<IntentFingerprint>().is_err());
        }
    }
    #[test]
    fn persistent_coordinates_reject_invalid_numbers_and_interchange() {
        assert!(OperationId::try_from(Uuid::nil()).is_err());
        assert!("00000000-0000-0000-0000-000000000000"
            .parse::<OperationId>()
            .is_err());
        for id in ["-1", "0", "2147483648", "true", "\"1\"", "1.1"] {
            assert!(serde_json::from_str::<DeviceId>(id).is_err());
        }
        assert_eq!(DeviceId::try_from(i32::MAX).map(i32::from), Ok(i32::MAX));
        for revision in ["-1", "0", "01", "+1", "9223372036854775808"] {
            assert!(revision.parse::<PolicyRevision>().is_err());
            assert!(revision.parse::<BindingRevision>().is_err());
            assert!(revision.parse::<ConfigurationRevision>().is_err());
        }
        for invalid in [
            "0",
            "1",
            "true",
            "null",
            "\"01\"",
            "\"-1\"",
            "\"9223372036854775808\"",
        ] {
            assert!(serde_json::from_str::<ConfigurationRevision>(invalid).is_err());
            assert!(serde_json::from_str::<BindingRevision>(invalid).is_err());
        }
        let revision =
            ConfigurationRevision::try_from(i64::MAX).expect("maximum configuration revision");
        assert_eq!(
            serde_json::to_string(&revision).expect("serialized revision"),
            format!("\"{}\"", i64::MAX)
        );
        assert!(revision.checked_next().is_none());
        assert_eq!(
            AppRevision::try_from(i64::MAX)
                .ok()
                .and_then(AppRevision::checked_next),
            None
        );
        assert!(serde_json::from_str::<AppRevision>("1").is_err());
    }
}
