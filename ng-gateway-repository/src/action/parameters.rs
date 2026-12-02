//! Native Parameters decoding with a closed pre-admission proof, not a replacement parser.
//!
//! The original serde_json::from_slice remains the only semantic decoder. A Value
//! footprint scan is only an upper bound for String and nested Value backing;
//! its failure never becomes a caller-visible syntax or type decision.

use super::read::{ActionRow, ReadError};
use ng_gateway_domain::{
    domain::action::{Parameter, Parameters},
    json_bound::{prefix_graph_bound, value_bound_from_slice},
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::Shared,
};
use std::alloc::Layout;

/// Every native Parameter field name, including optional/defaulted fields.
const FIELDS: [&str; 12] = [
    "name",
    "key",
    "dataType",
    "required",
    "defaultValue",
    "maxValue",
    "minValue",
    "transformDataType",
    "transformScale",
    "transformOffset",
    "transformNegate",
    "driverConfig",
];
/// Shortest valid native struct sequence: two empty Strings, two true booleans,
/// eight scalar zeroes, eleven commas and two brackets. It is a syntax bound only.
const MIN_PARAMETER_BYTES: usize = 33;

/// Pinned u8 growth/shrink peak including old backing and its replacement.
fn text_peak(length: usize) -> Option<usize> {
    length.checked_add(length.checked_mul(2)?.max(8))
}
/// Decimal width without allocating a diagnostic before its receipt.
fn digits(mut value: usize) -> usize {
    let mut width = 1;
    while value >= 10 {
        value /= 10;
        width += 1;
    }
    width
}
/// All input-bearing diagnostics reachable through native Parameters/Parameter.
fn error_length(input_bytes: usize) -> Option<usize> {
    let debug = input_bytes.checked_mul(6)?.checked_add(2)?;
    let string = "string ".len().checked_add(debug)?;
    let floating = "floating point `"
        .len()
        .checked_add(24)?
        .checked_add("`".len())?;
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
        "a sequence",
        "struct Parameter",
        "a string",
        "i16",
        "a boolean",
        "f64",
        "a JSON value",
    ]
    .into_iter()
    .map(str::len)
    .max()?;
    let invalid = "invalid value: "
        .len()
        .checked_add(unexpected)?
        .checked_add(", expected ".len())?
        .checked_add(expected)?;
    let field = FIELDS.into_iter().map(str::len).max()?;
    let missing = "missing field `"
        .len()
        .checked_add(field)?
        .checked_add("`".len())?;
    let duplicate = "duplicate field `"
        .len()
        .checked_add(field)?
        .checked_add("`".len())?;
    let length = "invalid length "
        .len()
        .checked_add(digits(input_bytes))?
        .checked_add(", expected ".len())?
        .checked_add("struct Parameter with 12 elements".len())?;
    // DataType's unchanged serde_repr i16 discriminants are0 through14.
    let names = [
        "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14",
    ];
    let payload = names
        .iter()
        .try_fold(0usize, |sum, name| sum.checked_add(name.len()))?;
    let repr = "invalid value: "
        .len()
        .checked_add("-32768".len())?
        .checked_add(", expected one of: ".len())?
        .checked_add(payload)?
        .checked_add((names.len() - 1).checked_mul(", ".len())?)?;
    // Footprint-scan diagnostics are discarded, but their fixed message allocation
    // still occurs under the same working receipt before native decoding starts.
    let scan = [
        "JSON recursion limit",
        "JSON node overflow",
        "JSON map overflow",
        "JSON vector capacity overflow",
        "JSON vector layout overflow",
        "JSON vector peak overflow",
        "original JSON allocation admission refused",
        "invalid JSON input",
    ]
    .into_iter()
    .map(str::len)
    .max()?;
    [invalid, missing, duplicate, length, repr, scan]
        .into_iter()
        .max()
}

/// Decode exactly the original Parameters grammar after receiving all potential
/// owned backing. Native errors retain only their still-live diagnostic working
/// receipt; successful values retain their graph bound and actual Vec capacity.
pub(super) fn receive(
    input: &[u8],
    receiving: &Shared<DataLease>,
    output: &mut ByteLease,
) -> Result<Parameters, ReadError> {
    if !output.is_admitted_by(receiving.budget()) {
        return Err(ReadError::Capacity);
    }
    let original = receiving.budget();
    let error = error_length(input.len()).ok_or(ReadError::Capacity)?;
    let scratch = text_peak(input.len()).ok_or(ReadError::Capacity)?;
    let work = scratch
        .checked_add(text_peak(error).ok_or(ReadError::Capacity)?)
        .ok_or(ReadError::Capacity)?;
    let mut working = original.reserve(work).ok_or(ReadError::Capacity)?;
    let graph = match value_bound_from_slice(input, 0) {
        Ok(bound) => bound,
        Err(error) => {
            // A valid unknown field can contain a skipped1e9999 or deep subtree.
            // Never let this prepass outrank native Parameter's grammar or error.
            drop(error);
            prefix_graph_bound(input).ok_or(ReadError::Capacity)?
        }
    };
    // Native serde_json SeqAccess has no size_hint. Vec obtains each completed
    // Parameter before push, so no more than floor(N/33) elements can be pushed.
    let count = input.len() / MIN_PARAMETER_BYTES;
    let capacity = if count == 0 {
        0
    } else {
        count
            .max(4)
            .checked_next_power_of_two()
            .ok_or(ReadError::Capacity)?
    };
    let vector_peak =
        Layout::array::<Parameter>(capacity.checked_add(count).ok_or(ReadError::Capacity)?)
            .map_err(|_| ReadError::Capacity)?
            .size();
    let peak = graph
        .peak
        .checked_add(vector_peak)
        .ok_or(ReadError::Capacity)?;
    let mut data = original.reserve(peak).ok_or(ReadError::Capacity)?;
    match serde_json::from_slice::<Parameters>(input) {
        Ok(parameters) => {
            let actual_capacity = parameters.0.capacity();
            if actual_capacity > capacity {
                drop(parameters);
                return Err(ReadError::Capacity);
            }
            let retained = Layout::array::<Parameter>(actual_capacity)
                .ok()
                .and_then(|layout| graph.retained.checked_add(layout.size()));
            let Some(retained) = retained else {
                drop(parameters);
                return Err(ReadError::Capacity);
            };
            if !data.shrink_to(retained) {
                drop(parameters);
                return Err(ReadError::Capacity);
            }
            if !output.merge(&mut data) {
                drop(parameters);
                return Err(ReadError::Capacity);
            }
            Ok(parameters)
        }
        Err(error) => {
            // from_slice has destroyed its partial value and parser. Only native
            // error text survives; the data reservation can retire independently.
            drop(data);
            receiving
                .merge(&mut working)
                .map_err(|_| ReadError::Capacity)?;
            Err(ActionRow::json_error(error).into())
        }
    }
}
