//! Pre-admission for the actual Control JSON copies, not a substitute decoder.
//!
//! A streaming sink counts bytes/quotes/structural punctuation without retaining
//! serialized bytes. Source is deliberately closed: arbitrary stateful/custom
//! Serialize implementations and misleading sequence hints are not certified.
//! Successful copies keep an independent temporary ByteLease. Only native
//! diagnostics transfer to the caller receipt; copy work never accumulates there.
#![forbid(unsafe_code)]

use crate::{
    domain::control::{ControlAuthority, ControlRouteBinding},
    json_bound::{map_bound, prefix_graph_bound, value_bound_from_slice, ValueBound},
};
use ng_gateway_models::control::state::ControlOperationState;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::control::ControlOutcome;
use serde::{ser::SerializeMap, Serialize, Serializer};
use serde_json::{Error as JsonError, Value};
use std::{
    alloc::Layout,
    fmt::{self, Result as FmtResult, Write as FmtWrite},
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
};

/// Original native JSON errors remain distinct from receiving admission refusal.
#[derive(Debug, thiserror::Error)]
pub enum CopyError {
    /// The original domain or checked capacity arithmetic refused the copy.
    #[error("JSON receiving capacity exhausted")]
    Capacity,
    /// The unchanged native semantic operation rejected its input.
    #[error(transparent)]
    Json(JsonError),
}

/// The closed borrowed values used by current Control snapshot/evidence copies.
/// All native serialization hints describe their actual collections.
#[derive(Clone, Copy)]
pub enum Source<'a> {
    /// An existing native JSON graph.
    Value(&'a Value),
    /// A driver completion composed of Strings, native Values and Option fields.
    Outcome(&'a ControlOutcome),
    /// Preserve the exact original serialized operation-state enum.
    State(&'a ControlOperationState),
    /// The current physical-authority snapshot.
    Authority(&'a ControlAuthority),
    /// The current route snapshot, preserving its decimal revision adapters.
    Route(&'a ControlRouteBinding),
    /// An existing admitted diagnostic or other borrowed text.
    Text(&'a str),
}
impl Serialize for Source<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value(value) => value.serialize(serializer),
            Self::Outcome(value) => value.serialize(serializer),
            Self::State(value) => value.serialize(serializer),
            Self::Authority(value) => value.serialize(serializer),
            Self::Route(value) => value.serialize(serializer),
            Self::Text(value) => value.serialize(serializer),
        }
    }
}

impl Source<'_> {
    /// Existing decimal_revision adapters allocate one u64 String at a time.
    /// Chrono0.4.45 DateTime<Utc> and UUID stream their formatting to this sink;
    /// native to_value collect_str backing is covered separately by graph growth.
    fn adapter_work(self) -> Result<usize, CopyError> {
        match self {
            Self::Authority(_) | Self::Route(_) => {
                let mut maximum = u64::MAX;
                let mut digits = 1usize;
                while maximum >= 10 {
                    maximum /= 10;
                    digits += 1;
                }
                text_peak(digits, 8)
            }
            _ => Ok(0),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Meter {
    bytes: usize,
    arrays: usize,
    commas: usize,
    colons: usize,
    strings: usize,
    quoted: bool,
    escaped: bool,
    overflow: bool,
}
impl Write for Meter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let mut next = *self;
        let counted = (|| -> Option<()> {
            next.bytes = next.bytes.checked_add(bytes.len())?;
            for byte in bytes.iter().copied() {
                if next.quoted {
                    if next.escaped {
                        next.escaped = false;
                    } else if byte == b'\\' {
                        next.escaped = true;
                    } else if byte == b'"' {
                        next.quoted = false;
                    }
                } else {
                    match byte {
                        b'"' => {
                            next.quoted = true;
                            next.strings = next.strings.checked_add(1)?;
                        }
                        b'[' => next.arrays = next.arrays.checked_add(1)?,
                        b',' => next.commas = next.commas.checked_add(1)?,
                        b':' => next.colons = next.colons.checked_add(1)?,
                        _ => {}
                    }
                }
            }
            Some(())
        })();
        if counted.is_none() {
            self.overflow = true;
            return Err(StdErrorKind::OutOfMemory.into());
        }
        *self = next;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
impl Meter {
    /// Same structural prefix lemma as json_bound::prefix_graph_bound.
    /// Formatting paths additionally cover native collect_str String growth.
    fn graph(self, formatted: bool) -> Result<ValueBound, CopyError> {
        let elements = add(self.commas, self.arrays)?;
        let slots = add(mul(elements, 2)?, mul(self.arrays, 4)?)?;
        let vectors = Layout::array::<Value>(slots)
            .map_err(|_| CopyError::Capacity)?
            .size();
        let map = map_bound(1).map_err(|_| CopyError::Capacity)?;
        let (text_retained, text_peak) = if formatted {
            // Per string: C(l)<=2*l+8, H(l)<=3*l+8. The sum of
            // decoded string lengths is <= serialized N; Q counts real strings.
            (
                add(mul(self.bytes, 2)?, mul(self.strings, 8)?)?,
                add(mul(self.bytes, 3)?, mul(self.strings, 8)?)?,
            )
        } else {
            (self.bytes, self.bytes)
        };
        Ok(ValueBound {
            retained: add(
                add(text_retained, vectors)?,
                mul(self.colons, map.retained)?,
            )?,
            peak: add(
                add(text_peak, mul(vectors, 2)?)?,
                mul(self.colons, map.peak)?,
            )?,
        })
    }
}
fn add(left: usize, right: usize) -> Result<usize, CopyError> {
    left.checked_add(right).ok_or(CopyError::Capacity)
}
fn mul(left: usize, right: usize) -> Result<usize, CopyError> {
    left.checked_mul(right).ok_or(CopyError::Capacity)
}
fn text_peak(length: usize, minimum: usize) -> Result<usize, CopyError> {
    add(length, mul(length, 2)?.max(minimum))
}
fn reserve(original: &ByteBudget, bytes: usize) -> Result<ByteLease, CopyError> {
    original.reserve(bytes).ok_or(CopyError::Capacity)
}
fn shrink(credit: &mut ByteLease, bytes: usize) -> Result<(), CopyError> {
    if credit.shrink_to(bytes) {
        Ok(())
    } else {
        Err(CopyError::Capacity)
    }
}
/// These sources have no data-dependent serialization rejection. Reserve the
/// pinned native serializer's fixed key/number diagnostics as a defensive owner;
/// native copy/serialization below remains the semantic operation.
fn serialization_work(adapter_work: usize, original: &ByteBudget) -> Result<ByteLease, CopyError> {
    let error = [
        "key must be a string",
        "number out of range",
        "float key must be finite (got NaN or +/-inf)",
    ]
    .into_iter()
    .map(str::len)
    .max()
    .ok_or(CopyError::Capacity)?;
    reserve(original, add(adapter_work, text_peak(error, 8)?)?)
}
fn native_error(error: JsonError, mut work: ByteLease, receiving: &Shared<DataLease>) -> CopyError {
    struct Count(usize);
    impl FmtWrite for Count {
        fn write_str(&mut self, text: &str) -> FmtResult {
            self.0 = self.0.checked_add(text.len()).ok_or(fmt::Error)?;
            Ok(())
        }
    }
    let mut count = Count(0);
    let retained = fmt::write(&mut count, format_args!("{error}"))
        .map_err(|_| CopyError::Capacity)
        .and_then(|()| text_peak(count.0, 8));
    match retained {
        Ok(bytes) if work.shrink_to(bytes) && receiving.merge(&mut work).is_ok() => {
            CopyError::Json(error)
        }
        _ => CopyError::Capacity,
    }
}

/// The meter is not a parser and never validates depth, nodes or canonical size.
/// Closed native serializers can fail here only through the checked sink.
fn measure(value: &impl Serialize) -> Result<Meter, CopyError> {
    let mut meter = Meter::default();
    match serde_json::to_writer(&mut meter, value) {
        Ok(()) => Ok(meter),
        Err(_) if meter.overflow => Err(CopyError::Capacity),
        Err(error) => Err(CopyError::Json(error)),
    }
}

/// Copy an existing Value with the original Clone operation after admission.
pub fn copy_value(
    receiving: &Shared<DataLease>,
    value: &Value,
) -> Result<BackingOwner<Value, ByteLease>, CopyError> {
    let work = serialization_work(0, receiving.budget())?;
    let meter = match measure(value) {
        Ok(meter) => meter,
        Err(CopyError::Json(error)) => return Err(native_error(error, work, receiving)),
        Err(error) => return Err(error),
    };
    let bound = meter.graph(false)?;
    let mut credit = reserve(receiving.budget(), bound.peak)?;
    let copied = value.clone();
    shrink(&mut credit, bound.retained)?;
    Ok(BackingOwner::new(copied, credit))
}

/// Build one of the closed snapshots with the original native to_value operation.
pub fn to_value(
    receiving: &Shared<DataLease>,
    source: Source<'_>,
) -> Result<BackingOwner<Value, ByteLease>, CopyError> {
    construct(receiving, source.adapter_work()?, &source)
}

/// Construct this closed native producer directly into the actual same-domain result receiver.
pub fn to_value_into(
    receiving: &Shared<DataLease>,
    source: Source<'_>,
    output: &mut ByteLease,
) -> Result<Value, CopyError> {
    construct_into(receiving, source.adapter_work()?, &source, output)
}

struct Field<'a> {
    key: &'static str,
    source: Source<'a>,
}
impl Serialize for Field<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(self.key, &self.source)?;
        map.end()
    }
}
/// Preserve a single-field json! envelope, including driverCompletion and diagnostics.
pub fn field(
    receiving: &Shared<DataLease>,
    key: &'static str,
    source: Source<'_>,
) -> Result<BackingOwner<Value, ByteLease>, CopyError> {
    construct(receiving, source.adapter_work()?, &Field { key, source })
}
struct Fields<'a, 'b>(&'a [(&'static str, Source<'b>)]);
impl Serialize for Fields<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, source) in self.0 {
            map.serialize_entry(key, source)?;
        }
        map.end()
    }
}
/// Build the actual multi-field evidence envelope without a prior unadmitted Value.
/// Entries keep their original order and duplicate keys retain native last-value semantics.
pub fn fields(
    receiving: &Shared<DataLease>,
    fields: &[(&'static str, Source<'_>)],
) -> Result<BackingOwner<Value, ByteLease>, CopyError> {
    // Only one custom decimal adapter runs at a time. Values retained from
    // previous entries are already included in the aggregate graph bound.
    let adapter = fields.iter().try_fold(0usize, |peak, (_, source)| {
        source.adapter_work().map(|work| peak.max(work))
    })?;
    construct(receiving, adapter, &Fields(fields))
}

fn construct(
    receiving: &Shared<DataLease>,
    adapter_work: usize,
    value: &impl Serialize,
) -> Result<BackingOwner<Value, ByteLease>, CopyError> {
    let mut output = ByteLease::new(receiving.budget().clone());
    let copied = construct_into(receiving, adapter_work, value, &mut output)?;
    Ok(BackingOwner::new(copied, output))
}

fn construct_into(
    receiving: &Shared<DataLease>,
    adapter_work: usize,
    value: &impl Serialize,
    output: &mut ByteLease,
) -> Result<Value, CopyError> {
    if !output.is_admitted_by(receiving.budget()) {
        return Err(CopyError::Capacity);
    }
    let work = serialization_work(adapter_work, receiving.budget())?;
    let meter = match measure(value) {
        Ok(meter) => meter,
        Err(CopyError::Json(error)) => return Err(native_error(error, work, receiving)),
        Err(error) => return Err(error),
    };
    let bound = meter.graph(true)?;
    let mut credit = reserve(receiving.budget(), bound.peak)?;
    let copied = match serde_json::to_value(value) {
        Ok(value) => value,
        Err(error) => return Err(native_error(error, work, receiving)),
    };
    // Keep formatted String-capacity upper bounds, not only N decoded bytes.
    shrink(&mut credit, bound.retained)?;
    if !output.merge(&mut credit) {
        drop(copied);
        return Err(CopyError::Capacity);
    }
    Ok(copied)
}

/// Serialize an already owned Value while both its source and output backing live.
pub fn to_string(
    receiving: &Shared<DataLease>,
    value: &Value,
) -> Result<BackingOwner<String, ByteLease>, CopyError> {
    let work = serialization_work(0, receiving.budget())?;
    let meter = match measure(value) {
        Ok(meter) => meter,
        Err(CopyError::Json(error)) => return Err(native_error(error, work, receiving)),
        Err(error) => return Err(error),
    };
    let mut credit = reserve(receiving.budget(), text_peak(meter.bytes, 128)?)?;
    let text = match serde_json::to_string(value) {
        Ok(text) => text,
        Err(error) => return Err(native_error(error, work, receiving)),
    };
    shrink(&mut credit, text.capacity())?;
    Ok(BackingOwner::new(text, credit))
}

/// Decode one actual canonical/snapshot String using original full-slice semantics.
pub fn parse(
    receiving: &Shared<DataLease>,
    text: &str,
) -> Result<BackingOwner<Value, ByteLease>, CopyError> {
    let mut output = ByteLease::new(receiving.budget().clone());
    let value = parse_into(receiving, text, &mut output)?;
    Ok(BackingOwner::new(value, output))
}

/// Decode native JSON into a caller-owned temporary aggregate without recharging.
/// The caller declares `output` before its partial records and keeps it until
/// their actual retirement or transfer. Only native diagnostics join `receiving`
/// on failure; successful data joins `output` once after parser work has retired.
pub fn parse_into(
    receiving: &Shared<DataLease>,
    text: &str,
    output: &mut ByteLease,
) -> Result<Value, CopyError> {
    Input::Text(text).receive(receiving, output)
}

/// Decode original native bytes without changing UTF-8, recursion or full-slice errors.
pub fn parse_slice(
    receiving: &Shared<DataLease>,
    bytes: &[u8],
) -> Result<BackingOwner<Value, ByteLease>, CopyError> {
    let mut output = ByteLease::new(receiving.budget().clone());
    let value = Input::Bytes(bytes).receive(receiving, &mut output)?;
    Ok(BackingOwner::new(value, output))
}

/// Retain native byte-parser output directly in the caller's actual same-domain mutable owner.
pub fn parse_slice_into(
    receiving: &Shared<DataLease>,
    bytes: &[u8],
    output: &mut ByteLease,
) -> Result<Value, CopyError> {
    Input::Bytes(bytes).receive(receiving, output)
}

/// The actual two native entry points share backing admission, not decoding semantics.
enum Input<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
}
impl<'a> Input<'a> {
    fn bytes(&self) -> &'a [u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Bytes(bytes) => bytes,
        }
    }

    fn receive(
        self,
        receiving: &Shared<DataLease>,
        output: &mut ByteLease,
    ) -> Result<Value, CopyError> {
        if !output.is_admitted_by(receiving.budget()) {
            return Err(CopyError::Capacity);
        }
        let bytes = self.bytes();
        // Measurement supplies a bound, never the semantic JSON verdict.
        let work = reserve(receiving.budget(), add(mul(bytes.len(), 10)?, 4096)?)?;
        let bound = match value_bound_from_slice(bytes, 0) {
            Ok(bound) => bound,
            Err(error) => {
                drop(error);
                prefix_graph_bound(bytes).ok_or(CopyError::Capacity)?
            }
        };
        let mut credit = reserve(receiving.budget(), bound.peak)?;
        let parsed = match self {
            Self::Text(text) => serde_json::from_str(text),
            Self::Bytes(bytes) => serde_json::from_slice(bytes),
        };
        let value = match parsed {
            Ok(value) => value,
            Err(error) => return Err(native_error(error, work, receiving)),
        };
        drop(work);
        shrink(&mut credit, bound.retained)?;
        if !output.merge(&mut credit) {
            drop(value);
            return Err(CopyError::Capacity);
        }
        Ok(value)
    }
}

/// Early canonical errors can be larger than a tiny successful JSON output.
/// validate_work owns one literal String. encoded_size keeps the Counter's
/// io::Error text alive while format! constructs the final InvalidInput String;
/// H8(E) includes that formatter's old and replacement backing. There is no
/// third invalid(...).to_owned copy in the current repository implementation.
fn canonical_diagnostic_peak() -> Result<usize, CopyError> {
    let validation = "control JSON exceeds depth or node-work budget".len();
    let counter = "control encoded payload limit exceeded".len();
    let encoded = add("control encoded payload rejected: ".len(), counter)?;
    Ok(validation.max(add(counter, text_peak(encoded, 8)?)?))
}

/// Fund the exact UTF-8 buffer or a surviving canonicalization diagnostic.
pub fn canonical_credit(original: &ByteBudget, value: &Value) -> Result<ByteLease, CopyError> {
    reserve(
        original,
        measure(value)?.bytes.max(canonical_diagnostic_peak()?),
    )
}

/// Retain both a native graph and its text when an upstream query builder clones metadata.
pub fn metadata_credit(original: &ByteBudget, value: &Value) -> Result<ByteLease, CopyError> {
    let meter = measure(value)?;
    reserve(
        original,
        add(meter.graph(false)?.peak, text_peak(meter.bytes, 128)?)?,
    )
}

#[cfg(test)]
#[path = "../../tests/unit/json_copy.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/json_copy/receiving.rs"]
mod receiving_tests;

#[cfg(test)]
#[path = "../../tests/unit/json_copy/slice.rs"]
mod slice_tests;

#[cfg(test)]
#[path = "../../tests/unit/json_copy/registration_target.rs"]
mod registration_target_tests;

#[cfg(test)]
#[path = "../../tests/unit/json_copy/into.rs"]
mod into_tests;
