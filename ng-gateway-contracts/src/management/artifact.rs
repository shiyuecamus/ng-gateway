//! Numeric artifact filters and lossless artifact lengths.

use serde::Serializer;
use serde_repr::Deserialize_repr;

/// How the catalog obtained a native artifact.
#[derive(Clone, Copy, Debug, Deserialize_repr, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema_repr))]
#[repr(i16)]
pub enum SourceType {
    /// Built into the distribution.
    BuiltIn = 0,
    /// Installed as a custom artifact.
    Custom = 1,
}

/// Operating system declared by a native artifact.
#[derive(Clone, Copy, Debug, Deserialize_repr, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema_repr))]
#[repr(i16)]
pub enum OsType {
    /// Windows.
    Windows = 0,
    /// Linux.
    Linux = 1,
    /// macOS.
    Mac = 2,
    /// Unrecognized operating system.
    Unknown = 3,
}

/// CPU architecture declared by a native artifact.
#[derive(Clone, Copy, Debug, Deserialize_repr, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema_repr))]
#[repr(i16)]
pub enum OsArch {
    /// 64-bit x86.
    X86_64 = 0,
    /// 64-bit Arm.
    Arm64 = 1,
    /// 32-bit Arm.
    Arm = 2,
    /// Unrecognized architecture.
    Unknown = 3,
}

/// Serialize the persisted signed size with its full decimal precision.
pub(super) fn serialize_size<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}
