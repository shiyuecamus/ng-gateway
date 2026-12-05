//! Text admission for the native PathId and PathEntityId receivers only.
//!
//! This counts new payload storage after match_info already exists. It does not
//! parse or normalize a path, inspect private control layouts, or account for
//! earlier router-owned storage. The pinned proof is in proof.json.

use actix_web::HttpRequest;
use std::io::{ErrorKind as StdErrorKind, Result as StdResult};

const FIELDS: &[&str] = &["id", "entity"];

// Map/key guards in the pinned native path deserializer. Both reviewed DTOs
// enter deserialize_struct -> deserialize_map, never a scalar/tuple fallback.
const STATIC_ERRORS: &[&str] = &["unexpected item", "Unexpected"];

fn add(left: usize, right: usize) -> StdResult<usize> {
    left.checked_add(right)
        .ok_or_else(|| StdErrorKind::OutOfMemory.into())
}

fn multiply(value: usize, factor: usize) -> StdResult<usize> {
    value
        .checked_mul(factor)
        .ok_or_else(|| StdErrorKind::OutOfMemory.into())
}

fn decimal_length(value: usize) -> StdResult<usize> {
    add(
        value.checked_ilog10().map_or(0, |digits| digits as usize),
        1,
    )
}

// Rust 1.99.1 str::Debug adds two quotes. An escaped Unicode scalar occupies
// at most 6/7/8/10 bytes for an original 1/2/3/4 UTF-8 bytes respectively.
fn debug_length(bytes: usize) -> StdResult<usize> {
    add(multiply(bytes, 6)?, 2)
}

// For the concrete format strings below, literal pieces are a subset of the
// completed output. fmt::Arguments starts with capacity <= 2*length; later
// String growth is max(2*old_capacity, required, 8).
fn formatted_capacity(length: usize) -> StdResult<usize> {
    if length == 0 {
        Ok(0)
    } else {
        Ok(multiply(length, 2)?.max(8))
    }
}

// Before growth, old_capacity < the next required length <= final length.
// During into_boxed_str, the old capacity and new length-sized payload may
// coexist. The same bound covers either operation, rather than adding two
// non-overlapping replacement peaks.
fn formatted_peak(length: usize) -> StdResult<usize> {
    add(length, formatted_capacity(length)?)
}

// Actix numeric failures materialize format!(...) before Error::custom takes
// its String and copies it again with to_string(). The first String survives
// while the second is produced and converted into Box<str>. The pinned String
// specialization makes the second copy exactly length-sized; using its larger
// general format/shrink bound is conservative and also covers format_args!
// missing/duplicate-field errors, which have no first owned message.
fn native_error_peak(length: usize) -> StdResult<usize> {
    add(formatted_capacity(length)?, formatted_peak(length)?)
}

// Unlike form_urlencoded/percent-encoding, Actix Quoter starts with Vec capacity
// N and never grows it: successful %HH decoding can only shorten that input.
// It then calls String::from_utf8_lossy(&data).into_owned(). Even valid UTF-8
// copies D bytes into a fresh String while the N-byte Vec is still alive.
// For invalid UTF-8, D <= N, U <= 3N and String capacity <= max(6N, 8).
// Its replacement peak is <= U + max(6N, 8). N + that peak also bounds the
// valid-UTF-8 copy and a plain borrowed segment's final serde String copy.
fn segment_text_peak(bytes: usize) -> StdResult<usize> {
    if bytes == 0 {
        return Ok(0);
    }
    let decoded_limit = multiply(bytes, 3)?;
    let string_capacity = multiply(decoded_limit, 2)?.max(8);
    add(bytes, add(decoded_limit, string_capacity)?)
}

fn error_length(longest_segment: usize, segment_count: usize) -> StdResult<usize> {
    // The diagnostic uses self.value from match_info, not the lossy decoded
    // numeric String and not a freshly parsed raw URI.
    let mut largest = add(
        add("can not parse ".len(), debug_length(longest_segment)?)?,
        " to a i32".len(),
    )?;

    for field in FIELDS {
        for prefix in ["missing field `", "duplicate field `"] {
            largest = largest.max(add(add(prefix.len(), field.len())?, "`".len())?);
        }
    }
    for message in STATIC_ERRORS {
        largest = largest.max(message.len());
    }

    // The reviewed struct derives use map access, so a missing capture produces
    // missing_field, not this scalar/tuple error. Include the native cardinality
    // texts for the two concrete arities as explicit conservative coverage;
    // this does not authorize tuple or other DTO receivers.
    for expected in [1usize, 2] {
        let length = add(
            add(
                add(
                    "wrong number of parameters: ".len(),
                    decimal_length(segment_count)?,
                )?,
                " expected ".len(),
            )?,
            decimal_length(expected)?,
        )?;
        largest = largest.max(length);
    }
    Ok(largest)
}

/// Reserve text payload before invoking the unchanged native Path extractor.
///
/// The sum of segment peaks covers a previously retained entity String while a
/// later id segment is decoded; only the first native error can be live. Both
/// reviewed DTOs have no validator attributes, so validation adds no text.
///
/// Success must shrink the local receipt only after native temporaries retire:
/// PathId retains zero payload bytes; PathEntityId retains entity.capacity().
/// On failure retain the full peak with the original native Error. Its current
/// default status is 404; an output adapter must preserve that status and text.
/// This bound neither changes PathConfig behavior nor covers a custom handler.
pub(super) fn text_peak(request: &HttpRequest) -> StdResult<usize> {
    let mut retained_and_working = 0usize;
    let mut longest_segment = 0usize;
    let mut segment_count = 0usize;
    for (_, value) in request.match_info().iter() {
        retained_and_working = add(retained_and_working, segment_text_peak(value.len())?)?;
        longest_segment = longest_segment.max(value.len());
        segment_count = add(segment_count, 1)?;
    }
    let diagnostic = native_error_peak(error_length(longest_segment, segment_count)?)?;
    add(retained_and_working, diagnostic)
}

/// Bound the pinned uuid1.28 human-readable parser without copying its input.
fn uuid_error_length() -> StdResult<usize> {
    let digits = usize::MAX.ilog10() as usize + 1;
    let error = [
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
    add("UUID parsing failed: ".len(), error)
}

/// Preserve the exact old DTO threshold; extend only scalar UUID's diagnostic term.
/// Native deserialize_str still enforces exactly one capture, uses the original
/// Quoter, accepts nil, and returns the original default404 on native errors.
pub(super) fn uuid_text_peak(request: &HttpRequest) -> StdResult<usize> {
    let original = text_peak(request)?;
    let mut longest_segment = 0usize;
    let mut segment_count = 0usize;
    for (_, value) in request.match_info().iter() {
        longest_segment = longest_segment.max(value.len());
        segment_count = add(segment_count, 1)?;
    }
    let prior = native_error_peak(error_length(longest_segment, segment_count)?)?;
    let diagnostic = prior.max(native_error_peak(uuid_error_length()?)?);
    add(original, diagnostic - prior)
}

// Source152 adds two concrete users of the unchanged bounds above.
// PhysicalAuthorityId's derived Deserialize calls Uuid::deserialize first and
// then TryFrom<Uuid>; its only extra error is the fixed non-nil authority text,
// shorter than uuid_error_length(). No additional parsing String survives.
// Scalar i32 uses text_peak(): its numeric diagnostic and one-capture errors
// are already included by error_length(), without adding positive-ID validation.
