//! Text-payload admission for the thirteen current query DTOs, not a generic Serde bound.
//!
//! The bound is pinned to Cargo.lock and rust-toolchain.toml. It charges URL text,
//! retained flatten/DTO text, one numeric adapter copy or validation-value copy, and
//! native diagnostic text. Third-party control layouts and allocator usable sizes are
//! outside this payload calculation. Native deserialization and validation stay unchanged.

use std::io::{ErrorKind as StdErrorKind, Result as StdResult};

const APP_DELETE_FIELDS: &[&str] = &["expected_revision"];

// Complete query field groups for the closed surface. The strict numbered roots
// also supply their full field lists when charging unknown-field diagnostics.
const FIELD_GROUPS: &[&[&str]] = &[
    &["name", "status", "sort_by", "sort_order"], // ChannelPageRequest
    &[
        "device_name",
        "device_type",
        "channel_id",
        "status",
        "sort_by",
        "sort_order",
    ], // DevicePageRequest
    &[
        "name",
        "key",
        "device_id",
        "type",
        "data_type",
        "access_mode",
        "sort_by",
        "sort_order",
    ], // PointPageRequest
    &["name", "command", "device_id", "sort_by", "sort_order"], // ActionPageRequest
    &["name", "plugin_id", "status"],             // AppPageRequest
    &["app_id"],                                  // AppSubPageRequest
    &["username", "email", "status"],             // User filter names
    &["name", "code", "status"],                  // Role filter names
    &[
        "name",
        "driver_type",
        "source",
        "version",
        "sdk_version",
        "os_type",
        "os_arch",
    ], // DriverPageRequest
    &[
        "name",
        "plugin_type",
        "source",
        "version",
        "sdk_version",
        "os_type",
        "os_arch",
    ], // PluginPageRequest: the same native text/enum classes as DriverPageRequest
    &["sortBy", "sortOrder"],                     // SortParams
    &["locale"],                                  // TemplateQuery
    APP_DELETE_FIELDS,                            // AppDeleteRequest
    &["page", "page_size"],                       // Numbered pages
    &["start_time", "end_time"],                  // Role, user and app creation ranges
];

// Rust 1.99.1 core::num::ParseIntError Display. NonZero/power-of-two outcomes are
// unreachable for these i16/i32/u32 DTO fields, but retaining their fixed texts
// also bounds the entire pinned error enum without an unexplained allowance.
const INTEGER_ERRORS: &[&str] = &[
    "cannot parse integer from empty string",
    "invalid digit found in string",
    "number too large to fit in target type",
    "number too small to fit in target type",
    "number would be zero for non-zero type",
    "number is not a power of two",
];

// serde_with 3.24.0 DisplayFromStr borrows the input for DateTime::from_str.
// Chrono 0.4.45 ParseError Display contains only these fixed texts, not the input.
const TIME_ERRORS: &[&str] = &[
    "input is out of range",
    "no possible date and time matching input",
    "input is not enough for unique date and time",
    "input contains invalid characters",
    "premature end of input",
    "trailing input",
    "bad or unsupported format string",
];

fn add(left: usize, right: usize) -> StdResult<usize> {
    left.checked_add(right)
        .ok_or_else(|| StdErrorKind::OutOfMemory.into())
}

fn multiply(value: usize, factor: usize) -> StdResult<usize> {
    value
        .checked_mul(factor)
        .ok_or_else(|| StdErrorKind::OutOfMemory.into())
}

fn sum_lengths(values: &[&str]) -> StdResult<usize> {
    values
        .iter()
        .try_fold(0, |total, value| add(total, value.len()))
}

// Rust str::Debug adds two quotes. Per Unicode scalar, escaped UTF-8 length is
// at most 6, 7, 8 or 10 for an original 1, 2, 3 or 4 bytes respectively. Thus 6*n+2
// bounds Debug text, including control characters and the lossy replacement scalar.
fn debug_string_length(bytes: usize) -> StdResult<usize> {
    add(multiply(bytes, 6)?, 2)
}

// fmt::Arguments initially reserves at most twice its static-piece length, which
// is at most the completed text length here. Subsequent u8 growth is
// max(2*old_capacity, required, 8). H also covers into_boxed_str shrink when the
// old String allocation and the replacement length-sized allocation coexist.
fn formatted_peak(length: usize) -> StdResult<usize> {
    add(length, multiply(length, 2)?.max(8))
}

// The locked serde_core de::OneOf implementation's exact textual punctuation, without allocating it.
fn one_of_length(names: &[&str]) -> StdResult<usize> {
    let payload = sum_lengths(names)?;
    match names.len() {
        0 => Err(StdErrorKind::InvalidInput.into()),
        1 => add(payload, 2),
        2 => add(add(payload, 4)?, " or ".len()),
        count => add(
            add(add(payload, multiply(count, 2)?)?, "one of ".len())?,
            multiply(count - 1, ", ".len())?,
        ),
    }
}

fn unknown_name_length(prefix: &str, bytes: usize, expected: &[&str]) -> StdResult<usize> {
    add(
        add(add(prefix.len(), bytes)?, "`, expected ".len())?,
        one_of_length(expected)?,
    )
}

// SourceType, OsType and OsArch are all repr(i16). serde_repr 0.1.21 prints
// decoded numbers in Display form, so even an invalid value occupies at most
// len("-32768") bytes; its original query spelling is not copied into this error.
fn repr_error_length(variants: &[&str]) -> StdResult<usize> {
    let head = add("invalid value: ".len(), "-32768".len())?;
    let values = sum_lengths(variants)?;
    match variants.len() {
        0 => Err(StdErrorKind::InvalidInput.into()),
        1 => add(add(head, ", expected ".len())?, values),
        2 => add(add(add(head, ", expected ".len())?, values)?, " or ".len()),
        count => add(
            add(add(head, ", expected one of: ".len())?, values)?,
            multiply(count - 1, ", ".len())?,
        ),
    }
}

fn native_error_length(decoded_bytes: usize) -> StdResult<usize> {
    // NumericOrNull first attempts &str. An owned Content::String cannot satisfy
    // that borrowed lifetime: this diagnostic is created even when its later
    // String branch successfully parses the number. Each failed branch drops
    // its error before the next branch; four simultaneous errors are not assumed.
    let mut largest = add(
        add(
            "invalid type: string ".len(),
            debug_string_length(decoded_bytes)?,
        )?,
        ", expected a borrowed string".len(),
    )?;

    // Sort directions share the native named-enum diagnostic. Artifact enum
    // filters are repr(i16), handled separately below. Strict page roots charge
    // their own complete field lists on top of this common calculation.
    largest = largest.max(unknown_name_length(
        "unknown variant `",
        decoded_bytes,
        &["asc", "desc"],
    )?);
    largest = largest.max(unknown_name_length(
        "unknown field `",
        decoded_bytes,
        APP_DELETE_FIELDS,
    )?);

    for fields in FIELD_GROUPS {
        for field in *fields {
            for prefix in ["missing field `", "duplicate field `"] {
                largest = largest.max(add(add(prefix.len(), field.len())?, "`".len())?);
            }
        }
    }
    for message in INTEGER_ERRORS.iter().chain(TIME_ERRORS.iter()) {
        largest = largest.max(message.len());
    }
    largest = largest.max("data did not match any variant of untagged enum NumericOrNull".len());
    largest = largest.max(repr_error_length(&["0", "1"])?);
    largest = largest.max(repr_error_length(&["0", "1", "2", "3"])?);
    Ok(largest)
}

fn validation_text_peak() -> StdResult<usize> {
    // The revision length check contributes one entry and one joined copy.
    let entry = "expected_revision:length".len();
    let message = add("Request validation failed: ".len(), entry)?;
    add(
        multiply(formatted_peak(entry)?, 2)?,
        formatted_peak(message)?,
    )
}

/// Reserve native query text work for the closed DTO surface before deserialization.
///
/// P = R + 3Q + max(H(E(Q)), V), with checked arithmetic and no parsing/allocation.
/// R = 12Q + 16K, where Q is the original UTF-8 query length and K is zero for an
/// empty query or Q+1 otherwise. Every nonempty form sequence consumes at least
/// one byte and separators consume one byte, so there are at most K name/value
/// components, including empty values. This needs no replacement URL parser.
///
/// On success, shrink the local ByteLease to the DTO's actual String
/// capacities only after validation has retired its temporaries, then publish
/// RequestInput's DataLease. On error, retain the full peak with the native error;
/// the admitted OutputBuffer owns the separately rendered response bytes.
/// This function does not authorize new DTOs or promise recoverable native OOM.
pub(super) fn text_peak(query_len: usize) -> StdResult<usize> {
    let components = if query_len == 0 {
        0
    } else {
        add(query_len, 1)?
    };
    let decoded = multiply(query_len, 3)?;
    let minimum_growth = multiply(components, 8)?;

    // For component N, D<=N and U<=3N. Percent capacity B<=2N+8;
    // lossy capacity L<=6N+8. N+B+U+L bounds both percent growth and
    // plus-buffer + percent-buffer + old/new lossy String coexistence.
    // Summing all components also covers retained unknown flatten strings,
    // keys, normal String fields, and final borrowed-to-owned copies. A decoded
    // owned component has capacity <=6N+8; a later ContentRef/String visitor
    // makes at most one independent 3N-byte final String in this closed set.
    // Their sum <=9N+8 fits inside 12N+16. That later copy does not overlap
    // this same component's URL-decoding/reallocation phase. Native flat struct
    // entries are normally moved by FlatStructAccess::entry.take(), not cloned.
    let percent_capacity = add(multiply(query_len, 2)?, minimum_growth)?;
    let lossy_capacity = add(multiply(decoded, 2)?, minimum_growth)?;
    let url_and_retained = add(
        add(query_len, percent_capacity)?,
        add(decoded, lossy_capacity)?,
    )?;

    // Native struct flatten transfers owned text; it does not clone each entry
    // once per flattened struct. One additional String exists in NumericOrNull,
    // or in validator's expected_revision Value::String clone. Those phases do
    // not overlap, and either copied string is at most 3Q UTF-8 bytes.
    let diagnostic = formatted_peak(native_error_length(decoded)?)?;
    let validation = validation_text_peak()?;
    add(add(url_and_retained, decoded)?, diagnostic.max(validation))
}

/// The operation discovery DTO adds native named enums, strict fields and UUID.
/// Keep this separate so all thirteen existing DTO admission thresholds stay exact.
fn control_operation_error_length(decoded_bytes: usize) -> StdResult<usize> {
    let mut largest = native_error_length(decoded_bytes)?;
    let fields = &[
        "audience",
        "unresolved_only",
        "state",
        "channel_id",
        "device_id",
        "authority_id",
        "from",
        "until",
        "cursor",
        "limit",
    ];
    for variants in [
        &["mine", "all"][..],
        &[
            "registered",
            "dispatching",
            "selected",
            "releasePending",
            "releasePendingLate",
            "awaitingTermination",
            "serviceAccepted",
            "partialServiceAccepted",
            "partialProtocolCompleted",
            "protocolSucceeded",
            "protocolRejected",
            "failedBeforeDispatch",
            "cancelled",
            "expired",
            "indeterminate",
            "resolvedByOperator",
        ][..],
    ] {
        largest = largest.max(unknown_name_length(
            "unknown variant `",
            decoded_bytes,
            variants,
        )?);
    }
    largest = largest.max(unknown_name_length(
        "unknown field `",
        decoded_bytes,
        fields,
    )?);
    // serde_urlencoded's bool adapter delegates to bool::from_str; its error
    // is fixed text. DateTime's native visitor borrows the decoded component,
    // and its complete ParseError message set is already listed below.
    largest = largest.max("provided string was not `true` or `false`".len());
    // uuid 1.28.0's human-readable visitor formats only one scalar and usize
    // fields, never the whole input. Count every reachable parse diagnostic,
    // including its Serde prefix. An invalid physical nil UUID has fixed text.
    let digits = usize::MAX.ilog10() as usize + 1;
    let uuid_error = [
        add("invalid character: found `` at ".len() + 4, digits)?,
        add("invalid length: expected 16 bytes, found ".len(), digits)?,
        add("invalid group count: expected 5, found ".len(), digits)?,
        add(
            "invalid group length in group : expected , found ".len() + 1 + 2,
            digits,
        )?,
        "non-UTF8 input".len(),
        "the UUID is nil".len(),
        add("invalid length: found ".len(), digits)?,
        "failed to parse a UUID".len(),
    ]
    .into_iter()
    .max()
    .ok_or(StdErrorKind::InvalidInput)?;
    largest = largest.max(add("UUID parsing failed: ".len(), uuid_error)?);
    largest = largest.max("physical authority must be a non-nil UUID".len());

    for field in fields {
        for prefix in ["missing field `", "duplicate field `"] {
            largest = largest.max(add(add(prefix.len(), field.len())?, "`".len())?);
        }
    }
    Ok(largest)
}

/// Extend only the native diagnostic maximum for the one operation-list DTO.
/// URL work, retained token text and H's boxed-error overlap are the
/// existing proven classes. Native DateTime/UUID parsing retains no input String.
/// Its no-op Validate implementation introduces no new validation allocation.
pub(crate) fn control_operation_text_peak(query_len: usize) -> StdResult<usize> {
    extended_text_peak(query_len, control_operation_error_length)
}

/// Preserve the shared formula and account for the native strict-field diagnostic.
pub(super) fn strict_fields_text_peak(query_len: usize, fields: &[&str]) -> StdResult<usize> {
    extended_text_peak(query_len, |decoded| {
        let unknown = unknown_name_length("unknown field `", decoded, fields)?;
        Ok(native_error_length(decoded)?.max(unknown))
    })
}

/// Bound the strict artifact query shared by driver and plugin routes.
pub(super) fn artifact_page_text_peak(query_len: usize, type_field: &str) -> StdResult<usize> {
    strict_fields_text_peak(
        query_len,
        &[
            "name",
            type_field,
            "source",
            "version",
            "sdk_version",
            "os_type",
            "os_arch",
            "page",
            "page_size",
        ],
    )
}

fn extended_text_peak(
    query_len: usize,
    native_error: impl FnOnce(usize) -> StdResult<usize>,
) -> StdResult<usize> {
    let original = text_peak(query_len)?;
    let decoded = multiply(query_len, 3)?;
    let validation = validation_text_peak()?;
    let old_diagnostic = formatted_peak(native_error_length(decoded)?)?.max(validation);
    let diagnostic = formatted_peak(native_error(decoded)?)?.max(validation);
    add(original, diagnostic - old_diagnostic)
}
