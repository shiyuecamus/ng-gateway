//! App-scoped storage wire. The host binds the app to the retained callback context.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// Raw key-value operations accepted by the host-owned store.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub enum ExtensionRequest<Key = String, Input = Value, Keys = Vec<String>> {
    /// Delete one key in this context's app.
    Delete { key: Key },
    /// Delete these exact keys together within the context's app.
    DeleteMany { keys: Keys },
    /// Check whether one key exists.
    Exists { key: Key },
    /// List the keys under the existing application limits.
    Keys,
    /// Remove all values within this context's app.
    Clear,
    /// Count the values within this context's app.
    Len,
    /// Look up one JSON value.
    GetRaw { key: Key },
    /// Persist one raw JSON value.
    SetRaw { key: Key, value: Input },
    /// Read only keys present in the application.
    GetManyRaw { keys: Keys },
}

/// A completed storage operation returned to the native caller.
#[derive(Debug, Deserialize, Serialize)]
pub enum ExtensionReply {
    /// A mutation completed without a value.
    Unit,
    /// The existence or deletion result.
    Bool(bool),
    /// Number of values deleted from the selected keys.
    Deleted(u64),
    /// Number of values deleted by clearing an application.
    Cleared(u64),
    /// Number of values in an application, encoded as a fixed-width integer.
    Length(u64),
    /// Keys visible in the application.
    Keys(Vec<String>),
    /// An existing value, including an explicitly stored JSON null.
    Value(Value),
    /// No key exists in this app.
    Missing,
    /// The subset of requested keys that existed.
    Map(HashMap<String, Value>),
}

/// The owning store's terminal failure, with its original classification.
#[derive(Debug, Deserialize, Serialize)]
pub enum ExtensionFailure {
    NotConnected,
    Configuration { message: String },
    Resource { resource: String },
    Runtime { reason: String },
    Serialization { reason: String },
    Storage { reason: String },
    Timeout { timeout_ms: u64, operation: String },
}
