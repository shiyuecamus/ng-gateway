//! Field updates with explicit presence and null semantics.

use serde::{de::Error as _, Deserialize, Deserializer};
use thiserror::Error;

/// A change to a field that always has a value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Patch<T> {
    /// Keep the current value when the field was omitted.
    #[default]
    Keep,
    /// Replace the current value with the supplied value.
    Set(T),
}

/// A change to a field that may have no value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NullablePatch<T> {
    /// Keep the current value when the field was omitted.
    #[default]
    Keep,
    /// Replace the current value with the supplied value.
    Set(T),
    /// Clear the current value when the field was explicitly null.
    Clear,
}

/// A present non-nullable field requires a concrete value.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[error("expected a value for the patch field")]
pub struct NullPatch;

impl<T> TryFrom<Option<T>> for Patch<T> {
    type Error = NullPatch;

    /// Interpret the value of a field that was present in the request.
    fn try_from(value: Option<T>) -> Result<Self, Self::Error> {
        value.map(Self::Set).ok_or(NullPatch)
    }
}

impl<T> From<Option<T>> for NullablePatch<T> {
    /// Interpret the value of a field that was present in the request.
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Clear, Self::Set)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(Option::<T>::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for NullablePatch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<T>::deserialize(deserializer).map(Self::from)
    }
}
