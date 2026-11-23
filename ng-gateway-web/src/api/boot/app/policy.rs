//! Original Value-to-policy conversion and its closed input-bearing text bound.
//!
//! The Value graph and slice-parser scratch are admitted by the caller. This
//! module covers native typed-error text and the original DbErr String copy.
//! Third-party control layouts and allocator usable sizes are not claimed here.

use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_repository::app::read::AppRow;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use ng_gateway_sdk::{northward::model::QueuePolicy, retry::RetryPolicy};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Retry's actual deny-unknown-fields names, in the native derive's order.
const RETRY_FIELDS: [&str; 6] = [
    "maxAttempts",
    "initialIntervalMs",
    "maxIntervalMs",
    "randomizationFactor",
    "multiplier",
    "maxElapsedTimeMs",
];
/// Queue's original mandatory fields; ordinary and reply defaults remain native serde defaults.
const QUEUE_REQUIRED: [&str; 6] = [
    "latestCapacity",
    "latestMaxBytes",
    "deliveryMaxInFlight",
    "deliveryMaxPayloadBytes",
    "deliveryTimeoutMs",
    "deliveryRetryMs",
];
/// Every reachable semantic validation diagnostic; none interpolates input values.
const VALIDATION_MESSAGES: [&str; 5] = [
    "Retry intervals must be positive and ordered",
    "Retry jitter must be finite within [0, 1] and multiplier finite and at least 1",
    "Maximum retry interval exceeds the monotonic timer range",
    "invalid independent reply budget: positive retained counts and bytes, reply flight within count, and in-flight reply payloads within reply bytes are required",
    "invalid latest-state delivery budget: positive limits, at least two delivery slots, and in-flight payloads within the byte budget are required",
];

/// Checked byte addition fails closed before any corresponding allocation.
fn add(left: usize, right: usize) -> Option<usize> {
    left.checked_add(right)
}
/// Pinned std String growth/shrink peak with old and replacement backing alive.
fn text_peak(length: usize) -> Option<usize> {
    add(length, length.checked_mul(2)?.max(8))
}
/// Decimal usize width without materializing a diagnostic beforehand.
fn digits(mut value: usize) -> usize {
    let mut length = 1;
    while value >= 10 {
        value /= 10;
        length += 1;
    }
    length
}
/// Largest native message for only RetryPolicy and QueuePolicy from a Value.
fn error_length(input_bytes: usize) -> Option<usize> {
    let debug = add(input_bytes.checked_mul(6)?, 2)?;
    let string = add("string ".len(), debug)?;
    // serde_json 1.0.154 uses the actual locked zmij 1.0.23 Buffer of24 bytes.
    let floating = add("floating point `".len(), 24)?.checked_add("`".len())?;
    let unexpected = [
        string,
        floating,
        "integer `-9223372036854775808`".len(),
        "integer `18446744073709551615`".len(),
        "boolean `false`".len(),
        "null".len(),
        "map".len(),
        "sequence".len(),
    ]
    .into_iter()
    .max()?;
    let expected = [
        "i16",
        "u32",
        "u64",
        "f64",
        "a boolean",
        "struct RetryPolicy",
        "struct QueuePolicy",
    ]
    .into_iter()
    .map(str::len)
    .max()?;
    let invalid = add("invalid value: ".len(), unexpected)?
        .checked_add(", expected ".len())?
        .checked_add(expected)?;
    // serde_core OneOf uses backticks around each field and comma-space joins.
    let names = RETRY_FIELDS
        .iter()
        .try_fold(0usize, |total, field| add(total, field.len()))?;
    let one_of = add("one of ".len(), names)?
        .checked_add(RETRY_FIELDS.len().checked_mul(2)?)?
        .checked_add((RETRY_FIELDS.len() - 1).checked_mul(", ".len())?)?;
    let unknown = add("unknown field `".len(), input_bytes)?
        .checked_add("`, expected ".len())?
        .checked_add(one_of)?;
    let missing = add(
        "missing field `".len(),
        QUEUE_REQUIRED.into_iter().map(str::len).max()?,
    )?
    .checked_add("`".len())?;
    let sequence_expected = [
        "struct RetryPolicy with 6 elements",
        "struct QueuePolicy with 15 elements",
        "fewer elements in array",
    ]
    .into_iter()
    .map(str::len)
    .max()?;
    let sequence = add("invalid length ".len(), digits(input_bytes))?
        .checked_add(", expected ".len())?
        .checked_add(sequence_expected)?;
    let repr =
        add("invalid value: ".len(), "-32768".len())?.checked_add(", expected 0 or 1".len())?;
    [invalid, unknown, missing, sequence, repr]
        .into_iter()
        .max()
}

/// Preserve owned from_value semantics: duplicate keys have already collapsed,
/// sequence representations remain valid, and native errors have no source position.
fn decode<T: DeserializeOwned + Copy>(
    value: Value,
    input_bytes: usize,
    receiving: &Shared<DataLease>,
) -> WebResult<T> {
    let error_bytes = error_length(input_bytes).ok_or(WebError::TooManyRequests)?;
    // Error's boxed message coexists with the entire second String growth in
    // error.to_string(); the caller independently retains the consumed Value lease.
    let peak = add(
        error_bytes,
        text_peak(error_bytes).ok_or(WebError::TooManyRequests)?,
    )
    .ok_or(WebError::TooManyRequests)?;
    let mut working = receiving
        .budget()
        .reserve(peak)
        .ok_or(WebError::TooManyRequests)?;
    match serde_json::from_value(value) {
        Ok(policy) => Ok(policy),
        Err(error) => {
            receiving
                .merge(&mut working)
                .map_err(|_| WebError::TooManyRequests)?;
            Err(AppRow::policy_error(error.to_string()).into())
        }
    }
}

/// Decode the first stored policy without running its semantic validation early.
pub(super) fn retry(
    value: Value,
    bytes: usize,
    receiving: &Shared<DataLease>,
) -> WebResult<RetryPolicy> {
    decode(value, bytes, receiving)
}
/// Decode the second stored policy before either semantic validation runs.
pub(super) fn queue(
    value: Value,
    bytes: usize,
    receiving: &Shared<DataLease>,
) -> WebResult<QueuePolicy> {
    decode(value, bytes, receiving)
}
/// Preserve retry-then-queue validation after both original typed decodes complete.
pub(super) fn validate(
    retry: &RetryPolicy,
    queue: &QueuePolicy,
    receiving: &Shared<DataLease>,
) -> WebResult<()> {
    let peak = VALIDATION_MESSAGES
        .into_iter()
        .try_fold(0usize, |largest, message| {
            let displayed = add("Configuration error: ".len(), message.len())?;
            let peak = add(message.len(), text_peak(displayed)?)?;
            Some(largest.max(peak))
        })
        .ok_or(WebError::TooManyRequests)?;
    let mut working = receiving
        .budget()
        .reserve(peak)
        .ok_or(WebError::TooManyRequests)?;
    if let Err(error) = retry.validate() {
        receiving
            .merge(&mut working)
            .map_err(|_| WebError::TooManyRequests)?;
        return Err(AppRow::validation_error(error.to_string()).into());
    }
    if let Err(error) = queue.validate() {
        receiving
            .merge(&mut working)
            .map_err(|_| WebError::TooManyRequests)?;
        return Err(AppRow::validation_error(error.to_string()).into());
    }
    Ok(())
}
