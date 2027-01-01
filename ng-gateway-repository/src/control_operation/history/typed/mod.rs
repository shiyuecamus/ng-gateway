//! Native history JSON grammar with original-domain data and diagnostic ownership.
//! Content cache storage uses a separately qualified public-layout envelope;
//! no production code references Serde's version-private types.

use serde_json::{error::Category, Error as JsonError};
mod content_envelope;

use self::content_envelope::ContentEnvelope;
use crate::control_operation::ControlError;
use ng_gateway_domain::domain::control::ControlCancellation;
use ng_gateway_models::control::binding::{ControlBinding, ControlFootprint};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::Shared,
};
use std::{
    alloc::Layout,
    fmt::{self, Result as FmtResult, Write},
};

/// Borrow one native SQL TEXT value while decoding into an explicit receiving domain.
pub(super) struct HistoryJson<'a> {
    /// The existing native row owns these UTF-8 bytes throughout this synchronous decode.
    text: &'a str,
    /// Only still-live native diagnostics transfer here before the full history succeeds.
    receiving: &'a Shared<DataLease>,
}

impl<'a> HistoryJson<'a> {
    /// Bind the original row text and original receiving responsibility without copying.
    pub(super) fn new(text: &'a str, receiving: &'a Shared<DataLease>) -> Self {
        Self { text, receiving }
    }

    /// Decode the original five-field native cancellation, then transfer its actual backing.
    /// The caller declares output before partial records and keeps it through their retirement.
    pub(super) fn cancellation(
        self,
        output: &mut ByteLease,
    ) -> Result<ControlCancellation, ControlError> {
        let original = self.receiving.budget();
        let message = ErrorText::new(self.text.len(), HistoryKind::Cancellation)?;
        let peak = add(text_peak(self.text.len())?, text_peak(message.bytes)?)?;
        let working = original
            .reserve(peak)
            .ok_or(ControlError::ReceivingCapacity)?;
        let mut data = original
            .reserve(
                self.text
                    .len()
                    .checked_add(3 * size_of::<usize>())
                    .ok_or(ControlError::ReceivingCapacity)?,
            )
            .ok_or(ControlError::ReceivingCapacity)?;
        let value = match serde_json::from_str::<ControlCancellation>(self.text) {
            Ok(value) => value,
            Err(error) => {
                drop(data);
                return Err(self.native_error(error, working, message));
            }
        };
        drop(working);
        let retained = value
            .principal
            .capacity()
            .checked_add(value.idempotency_key.backing())
            .and_then(|n| n.checked_add(value.reason.capacity()));
        let Some(retained) = retained else {
            drop(value);
            return Err(ControlError::ReceivingCapacity);
        };
        if !data.shrink_to(retained) || !output.merge(&mut data) {
            drop(value);
            return Err(ControlError::ReceivingCapacity);
        }
        Ok(value)
    }

    /// Finish native binding JSON before the caller reads the two original stored limit columns.
    pub(super) fn binding(self) -> Result<BindingReceiving, ControlError> {
        let original = self.receiving.budget();
        let message = ErrorText::new(self.text.len(), HistoryKind::Binding)?;
        let cache = ContentEnvelope::new()
            .and_then(|envelope| envelope.native_work(self.text.as_bytes()))
            .ok_or(ControlError::ReceivingCapacity)?;
        let capacity = if cache.completed_footprints_upper == 0 {
            0
        } else {
            cache
                .completed_footprints_upper
                .max(4)
                .checked_next_power_of_two()
                .ok_or(ControlError::ReceivingCapacity)?
        };
        let vector = vector_bytes(capacity)?;
        let data_peak = add(mul(vector, 2)?, mul(self.text.len(), 2)?)?;
        let work_peak = add(
            add(cache.native_graph_peak, text_peak(self.text.len())?)?,
            add(text_peak(message.bytes)?, text_peak(20)?)?,
        )?;
        let working = original
            .reserve(work_peak)
            .ok_or(ControlError::ReceivingCapacity)?;
        let mut credit = original
            .reserve(data_peak)
            .ok_or(ControlError::ReceivingCapacity)?;
        let value = match serde_json::from_str::<ControlBinding>(self.text) {
            Ok(value) => value,
            Err(error) => {
                drop(credit);
                return Err(self.native_error(error, working, message));
            }
        };
        drop(working);
        if value.footprints.capacity() > capacity {
            drop(value);
            return Err(ControlError::ReceivingCapacity);
        }
        let retained = match binding_bytes(&value) {
            Ok(bytes) => bytes,
            Err(error) => {
                drop(value);
                return Err(error);
            }
        };
        if !credit.shrink_to(retained) {
            drop(value);
            return Err(ControlError::ReceivingCapacity);
        }
        Ok(BindingReceiving { value, credit })
    }

    /// Partial data and parser work have retired; retain only the live native message bound.
    fn native_error(
        &self,
        error: JsonError,
        mut working: ByteLease,
        message: ErrorText,
    ) -> ControlError {
        let retained = if error.classify() == Category::Data {
            let mut length = ErrorLength(0);
            if fmt::write(&mut length, format_args!("{error}")).is_err() {
                drop(error);
                return ControlError::ReceivingCapacity;
            }
            // Message is boxed str, so its payload is at most both the proved
            // message bound and full Display length (which also includes position).
            message.bytes.min(length.0)
        } else {
            // from_str has no I/O source. Syntax/EOF codes retain no owned input text.
            0
        };
        if !working.shrink_to(retained) || self.receiving.merge(&mut working).is_err() {
            drop(error);
            return ControlError::ReceivingCapacity;
        }
        ControlError::Encoding(error)
    }
}

/// A parsed binding remains owned while the reader checks its original stored limits.
pub(in crate::control_operation) struct BindingReceiving {
    /// Native typed data always retires before its independent receiving charge.
    value: ControlBinding,
    /// Temporary ownership is not permanently merged into the whole request.
    credit: ByteLease,
}
impl BindingReceiving {
    /// Copy this exact public binding before its original normalization, without JSON round trips.
    pub(in crate::control_operation) fn copy(
        source: &ControlBinding,
        max_footprints: usize,
        max_bytes: usize,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ControlError> {
        // Original business verdicts precede every new copy or admission refusal.
        source.validate(max_footprints, max_bytes)?;
        let mut credit = ByteLease::new(receiving.budget().clone());
        let mut footprints = Vec::new();
        let count = source.footprints.len();
        if !credit.grow(vector_bytes(count)?) {
            return Err(ControlError::ReceivingCapacity);
        }
        footprints
            .try_reserve_exact(count)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        if footprints.capacity() != count {
            return Err(ControlError::ReceivingCapacity);
        }
        let mut text = |value: &str| -> Result<String, ControlError> {
            if !credit.grow(value.len()) {
                return Err(ControlError::ReceivingCapacity);
            }
            let mut copied = String::new();
            copied
                .try_reserve_exact(value.len())
                .map_err(|_| ControlError::ReceivingCapacity)?;
            if copied.capacity() != value.len() {
                return Err(ControlError::ReceivingCapacity);
            }
            copied.push_str(value);
            Ok(copied)
        };
        for footprint in &source.footprints {
            footprints.push(match footprint {
                ControlFootprint::Object { space, key } => ControlFootprint::Object {
                    space: text(space)?,
                    key: text(key)?,
                },
                ControlFootprint::Range {
                    space,
                    start,
                    end_exclusive,
                } => ControlFootprint::Range {
                    space: text(space)?,
                    start: *start,
                    end_exclusive: *end_exclusive,
                },
                ControlFootprint::WholeAuthority => ControlFootprint::WholeAuthority,
            });
        }
        Ok(Self {
            value: ControlBinding {
                authority_id: source.authority_id,
                footprints,
                requires_termination: source.requires_termination,
                requires_release: source.requires_release,
            },
            credit,
        })
    }

    /// Preserve native validation order and old/new Vec overlap, then hand off actual backing.
    pub(in crate::control_operation) fn normalize(
        self,
        max_footprints: usize,
        max_bytes: usize,
        output: &mut ByteLease,
    ) -> Result<ControlBinding, ControlError> {
        // Binding order makes the data retire first on every early return below.
        let Self { mut credit, value } = self;
        let replacement = vector_bytes(value.footprints.len().max(1))?;
        let work = add(
            replacement,
            add(
                text_peak(20)?,
                text_peak("control binding bytes exceeded".len())?,
            )?,
        )?;
        let working = credit
            .budget()
            .reserve(work)
            .ok_or(ControlError::ReceivingCapacity)?;
        let value = value.normalize(max_footprints, max_bytes)?;
        let retained = match binding_bytes(&value) {
            Ok(bytes) => bytes,
            Err(error) => {
                drop(value);
                return Err(error);
            }
        };
        if !credit.shrink_to(retained) || !output.merge(&mut credit) {
            drop(value);
            return Err(ControlError::ReceivingCapacity);
        }
        drop(working);
        Ok(value)
    }
}

/// Count only the public final typed backing; normalization moves Strings without cloning.
fn binding_bytes(value: &ControlBinding) -> Result<usize, ControlError> {
    value.footprints.iter().try_fold(
        vector_bytes(value.footprints.capacity())?,
        |bytes, footprint| match footprint {
            ControlFootprint::Object { space, key } => {
                add(add(bytes, space.capacity())?, key.capacity())
            }
            ControlFootprint::Range { space, .. } => add(bytes, space.capacity()),
            ControlFootprint::WholeAuthority => Ok(bytes),
        },
    )
}
/// The only native typed vector allocated by this grammar.
fn vector_bytes(capacity: usize) -> Result<usize, ControlError> {
    Layout::array::<ControlFootprint>(capacity)
        .map(|layout| layout.size())
        .map_err(|_| ControlError::ReceivingCapacity)
}
/// Checked accounting never authorizes a wrapped capacity.
fn add(left: usize, right: usize) -> Result<usize, ControlError> {
    left.checked_add(right)
        .ok_or(ControlError::ReceivingCapacity)
}
/// Checked multiplication precedes its corresponding native allocation.
fn mul(left: usize, right: usize) -> Result<usize, ControlError> {
    left.checked_mul(right)
        .ok_or(ControlError::ReceivingCapacity)
}
/// Native u8 growth and String-to-boxed-str replacement retain old/new backing together.
fn text_peak(bytes: usize) -> Result<usize, ControlError> {
    add(bytes, mul(bytes, 2)?.max(8))
}
/// Decimal width of an input-derived length, without constructing a String.
fn digits(mut value: usize) -> usize {
    let mut width = 1;
    while value >= 10 {
        value /= 10;
        width += 1;
    }
    width
}

/// The only two typed grammars accepted by this history receiver.
#[derive(Clone, Copy)]
enum HistoryKind {
    /// Five-field cancellation metadata, with three owned Strings.
    Cancellation,
    /// Four-field binding with internally tagged native footprints.
    Binding,
}

/// Closed native diagnostic text bound; fixed native ErrorImpl control is not payload metering.
struct ErrorText {
    /// Maximum boxed message payload before the native position suffix is displayed.
    bytes: usize,
}
impl ErrorText {
    /// Enumerate the exact native templates reachable from these two pinned grammars.
    fn new(input_bytes: usize, kind: HistoryKind) -> Result<Self, ControlError> {
        let unexpected = [
            add("string ".len(), add(mul(input_bytes, 6)?, 2)?)?,
            "integer `-9223372036854775808`".len(),
            "integer `18446744073709551615`".len(),
            "boolean `false`".len(),
            "null".len(),
            "map".len(),
            "sequence".len(),
            // serde_json::Error overrides invalid_type/invalid_value. Its
            // JsonUnexpected Float branch uses pinned zmij's24-byte Buffer,
            // including ContentDeserializer<serde_json::Error> diagnostics.
            add("floating point ``".len(), 24)?,
        ]
        .into_iter()
        .max()
        .ok_or(ControlError::ReceivingCapacity)?;
        let (fields, expecting, sequence): (&[&str], &[&str], &[&str]) = match kind {
            HistoryKind::Cancellation => (
                &[
                    "requestId",
                    "principal",
                    "idempotencyKey",
                    "reason",
                    "requestedAt",
                ],
                &[
                    "struct ControlCancellation",
                    "a string",
                    "a formatted UUID string",
                    "an RFC 3339 formatted date and time string",
                ],
                &["struct ControlCancellation with 5 elements"],
            ),
            HistoryKind::Binding => (
                &[
                    "authorityId",
                    "footprints",
                    "requiresTermination",
                    "requiresRelease",
                    "kind",
                    "space",
                    "key",
                    "start",
                    "endExclusive",
                ],
                &[
                    "struct ControlBinding",
                    "internally tagged enum ControlFootprint",
                    "struct variant ControlFootprint::Object",
                    "struct variant ControlFootprint::Range",
                    "unit variant ControlFootprint::WholeAuthority",
                    "a sequence",
                    "a string",
                    "a boolean",
                    "a formatted UUID string",
                    "any value",
                    "field identifier",
                ],
                &[
                    "struct ControlBinding with 4 elements",
                    "struct variant ControlFootprint::Object with 2 elements",
                    "struct variant ControlFootprint::Range with 3 elements",
                ],
            ),
        };
        let expected = expecting
            .iter()
            .map(|value| value.len())
            .max()
            .ok_or(ControlError::ReceivingCapacity)?;
        let invalid = add(
            add(
                add("invalid value: ".len(), unexpected)?,
                ", expected ".len(),
            )?,
            expected,
        )?;
        let field = fields
            .iter()
            .map(|value| value.len())
            .max()
            .ok_or(ControlError::ReceivingCapacity)?;
        let missing = add("missing field ``".len(), field)?;
        let duplicate = add("duplicate field ``".len(), field)?;
        let sequence = sequence
            .iter()
            .map(|value| value.len())
            .max()
            .ok_or(ControlError::ReceivingCapacity)?;
        let length = add(
            add(
                add("invalid length ".len(), digits(input_bytes))?,
                ", expected ".len(),
            )?,
            sequence,
        )?;
        let name_sets: &[&[&str]] = match kind {
            HistoryKind::Cancellation => &[fields],
            HistoryKind::Binding => &[
                &[
                    "authorityId",
                    "footprints",
                    "requiresTermination",
                    "requiresRelease",
                ],
                &["space", "key"],
                &["space", "start", "endExclusive"],
                &["object", "range", "wholeAuthority"],
            ],
        };
        let mut unknown = 0;
        for names in name_sets {
            unknown = unknown.max(add(
                add(
                    add("unknown variant ``".len(), input_bytes)?,
                    ", expected ".len(),
                )?,
                Self::one_of(names)?,
            )?);
        }
        let fixed = [
            "physical authority must be a non-nil UUID",
            "address must be canonical unsigned decimal text",
            "cannot parse integer from empty string",
            "invalid digit found in string",
            "number too large to fit in target type",
            "number too small to fit in target type",
            "number would be zero for non-zero type",
            "number is not a power of two",
            "input is out of range",
            "no possible date and time matching input",
            "input is not enough for unique date and time",
            "input contains invalid characters",
            "premature end of input",
            "trailing input",
            "bad or unsupported format string",
        ]
        .into_iter()
        .map(str::len)
        .max()
        .ok_or(ControlError::ReceivingCapacity)?;
        Ok(Self {
            bytes: [
                invalid,
                missing,
                duplicate,
                length,
                unknown,
                fixed,
                Self::uuid(input_bytes)?,
            ]
            .into_iter()
            .max()
            .ok_or(ControlError::ReceivingCapacity)?,
        })
    }

    /// Match pinned Serde's OneOf separators without allocating expected-field text.
    fn one_of(names: &[&str]) -> Result<usize, ControlError> {
        let labels = names
            .iter()
            .try_fold(0, |sum, name| add(sum, add(name.len(), 2)?))?;
        match names.len() {
            0 => Ok("there are no fields".len()),
            1 => Ok(labels),
            2 => add(labels, " or ".len()),
            count => add(add("one of ".len(), labels)?, mul(count - 1, ", ".len())?),
        }
    }

    /// UUID1.28 errors keep only a fixed character or input-derived numeric lengths.
    fn uuid(input_bytes: usize) -> Result<usize, ControlError> {
        let width = digits(input_bytes);
        let body = [
            add(add("invalid character: found `` at ".len(), 4)?, width)?,
            add("invalid length: expected 16 bytes, found ".len(), width)?,
            add("invalid group count: expected 5, found ".len(), width)?,
            add(
                "invalid group length in group 4: expected 12, found ".len(),
                width,
            )?,
            add("invalid length: found ".len(), width)?,
            "non-UTF8 input".len(),
            "the UUID is nil".len(),
            "failed to parse a UUID".len(),
        ]
        .into_iter()
        .max()
        .ok_or(ControlError::ReceivingCapacity)?;
        add("UUID parsing failed: ".len(), body)
    }
}

/// Count actual error Display bytes without creating another diagnostic allocation.
struct ErrorLength(usize);
impl Write for ErrorLength {
    fn write_str(&mut self, text: &str) -> FmtResult {
        self.0 = self.0.checked_add(text.len()).ok_or(fmt::Error)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/control_operation/history/typed.rs"]
mod tests;
