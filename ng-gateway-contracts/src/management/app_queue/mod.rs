//! Management requests and receipts for scoped changes to an app queue.

use super::connection::DecimalU64;
use ng_gateway_models::change::Patch;
#[cfg(test)]
use schemars::{Schema, SchemaGenerator};
use serde::{
    de::{value::MapAccessDeserializer, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::fmt;
use uuid::Uuid;

/// Queue admission behavior at the ordinary mailbox limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize_repr, Serialize_repr)]
#[cfg_attr(test, derive(schemars::JsonSchema_repr))]
#[repr(i16)]
pub enum DropPolicy {
    /// Discard work that cannot take an immediate slot.
    Discard = 0,
    /// Wait within the configured lifetime for a slot.
    Block = 1,
}

/// Scoped queue settings supplied by the operator. Omission keeps the stored value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct AppQueuePatchRequest {
    /// Ordinary physical mailbox slots.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub capacity: Patch<DecimalU64>,
    /// Strategy when the ordinary mailbox fills.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DropPolicy"))]
    pub drop_policy: Patch<DropPolicy>,
    /// Maximum wait for an ordinary send in milliseconds.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub block_duration: Patch<DecimalU64>,
    /// Whether the disconnected ordinary buffer is enabled.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "bool"))]
    pub buffer_enabled: Patch<bool>,
    /// Ordinary disconnected event buffer slots.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub buffer_capacity: Patch<DecimalU64>,
    /// Lifetime of an ordinary disconnected event.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub buffer_expire_ms: Patch<DecimalU64>,
    /// Maximum latest-state point identities.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub latest_capacity: Patch<DecimalU64>,
    /// Combined retained and in-flight ordinary bytes.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub latest_max_bytes: Patch<DecimalU64>,
    /// Maximum concurrent ordinary deliveries.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub delivery_max_in_flight: Patch<DecimalU64>,
    /// Maximum encoded bytes in one delivery.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub delivery_max_payload_bytes: Patch<DecimalU64>,
    /// Overall lifetime for one delivery.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub delivery_timeout_ms: Patch<DecimalU64>,
    /// Wait before trying latest-state delivery again.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub delivery_retry_ms: Patch<DecimalU64>,
    /// Maximum retained reply reservations.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub reply_capacity: Patch<DecimalU64>,
    /// Combined retained and in-flight reply bytes.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub reply_max_bytes: Patch<DecimalU64>,
    /// Maximum concurrent independent replies.
    #[serde(default)]
    #[cfg_attr(test, schemars(with = "DecimalU64"))]
    pub reply_max_in_flight: Patch<DecimalU64>,
}

/// An edit of one already-inspected app revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct AppQueueEditRequest {
    /// Compare-and-swap token from the original app configuration.
    pub expected_revision: DecimalU64,
    /// Exact settings supplied by the operator.
    pub patch: AppQueuePatchRequest,
}

/// Submit a reviewed app queue edit under the caller's idempotency key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct AppQueueChangeRequest {
    /// Retain this identity when recovering the result of the same edit.
    #[cfg_attr(test, schemars(schema_with = "uuid_request_schema"))]
    pub request_id: Uuid,
    /// Reviewed edit at its original desired revision.
    pub edit: AppQueueEditRequest,
}

// The management wire admits named objects only. Delegate field decoding to the
// same derived Serde implementation instead of spelling an independent parser.
macro_rules! named_object {
    ($root:ty) => {
        impl<'de> Deserialize<'de> for $root {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct Named;

                impl<'de> Visitor<'de> for Named {
                    type Value = $root;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("a management object with named fields")
                    }

                    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                        <$root>::deserialize(MapAccessDeserializer::new(map))
                    }
                }

                deserializer.deserialize_map(Named)
            }
        }
    };
}

named_object!(AppQueuePatchRequest);
named_object!(AppQueueEditRequest);
named_object!(AppQueueChangeRequest);

#[cfg(test)]
fn uuid_request_schema(_: &mut SchemaGenerator) -> Schema {
    let hyphenated = "[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}";
    schemars::json_schema!({
        "type": "string",
        "pattern": format!(r"^(?:[0-9a-fA-F]{{32}}|{hyphenated}|\{{{hyphenated}\}}|[uU][rR][nN]:[uU][uU][iI][dD]:{hyphenated})$")
    })
}

/// Original settings in a read-only receipt. Null denotes an unmodified setting.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppQueuePatchView {
    /// Ordinary physical mailbox slots.
    pub capacity: Option<DecimalU64>,
    /// Strategy when the ordinary mailbox fills.
    pub drop_policy: Option<DropPolicy>,
    /// Maximum wait for an ordinary send in milliseconds.
    pub block_duration: Option<DecimalU64>,
    /// Whether the disconnected ordinary buffer is enabled.
    pub buffer_enabled: Option<bool>,
    /// Ordinary disconnected event buffer slots.
    pub buffer_capacity: Option<DecimalU64>,
    /// Lifetime of an ordinary disconnected event.
    pub buffer_expire_ms: Option<DecimalU64>,
    /// Maximum latest-state point identities.
    pub latest_capacity: Option<DecimalU64>,
    /// Combined retained and in-flight ordinary bytes.
    pub latest_max_bytes: Option<DecimalU64>,
    /// Maximum concurrent ordinary deliveries.
    pub delivery_max_in_flight: Option<DecimalU64>,
    /// Maximum encoded bytes in one delivery.
    pub delivery_max_payload_bytes: Option<DecimalU64>,
    /// Overall lifetime for one delivery.
    pub delivery_timeout_ms: Option<DecimalU64>,
    /// Wait before trying latest-state delivery again.
    pub delivery_retry_ms: Option<DecimalU64>,
    /// Maximum retained reply reservations.
    pub reply_capacity: Option<DecimalU64>,
    /// Combined retained and in-flight reply bytes.
    pub reply_max_bytes: Option<DecimalU64>,
    /// Maximum concurrent independent replies.
    pub reply_max_in_flight: Option<DecimalU64>,
}

/// Original version and settings that the caller reviewed.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppQueueEditView {
    /// Desired revision required at submission.
    pub expected_revision: DecimalU64,
    /// Exact edited and untouched fields.
    pub patch: AppQueuePatchView,
}

/// Durable app queue operation state.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AppQueuePhaseView {
    /// The original configuration owner durably committed the edit.
    DesiredCommitted,
    /// The installed actor acknowledged the policy and revision.
    Applied,
    /// The application was confirmed disabled at its new revision.
    SavedDisabled,
    /// The configuration remained durable after activation failed.
    ApplyFailed,
    /// Authorization ended before the durable edit could activate.
    AuthorityChanged,
    /// Activation returned, with the owner confirmation still pending.
    VerificationPending,
}

/// Durable identity and observed outcome of one app queue edit.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppQueueReceiptView {
    /// Stable operation identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub operation_id: Uuid,
    /// Current caller's idempotency identity.
    #[cfg_attr(test, schemars(with = "String"))]
    pub request_id: Uuid,
    /// Application that owns the desired policy.
    pub app_id: i32,
    /// Original reviewed intent.
    pub edit: AppQueueEditView,
    /// Durable new app configuration revision.
    pub desired_revision: DecimalU64,
    /// Last witnessed durable outcome.
    pub phase: AppQueuePhaseView,
    /// Exact app owner that acknowledged this edit if applied.
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub applied_owner_id: Option<Uuid>,
    /// UTC milliseconds when the revision was committed.
    pub created_at_ms: DecimalU64,
    /// UTC milliseconds of the last durable status.
    pub updated_at_ms: DecimalU64,
}

/// Fresh observation of the exact policy represented by a receipt.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppQueueOwnerView {
    /// Runtime owner holding the exact durable policy.
    #[cfg_attr(test, schemars(with = "String"))]
    pub owner_id: Uuid,
    /// Policy revision observed on that owner.
    pub policy_revision: DecimalU64,
}

/// Receipt returned during change, direct readback, and idempotency recovery.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AppQueueChangeView {
    /// Original app-scoped change.
    pub receipt: AppQueueReceiptView,
    /// Current runtime owner witnessed at that exact revision and policy.
    pub running: Option<AppQueueOwnerView>,
}

#[cfg(test)]
#[path = "../../../tests/unit/management/app_queue_change.rs"]
mod tests;
