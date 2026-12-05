//! Exact monitoring objects borrow a fully bounded ASDU; decoding never allocates or reads a clock.

use crate::{
    asdu::{
        Address, Elements, Error as AsduError, FixedPayload, Identifier, TypeId, IDENTIFIER_BYTES,
    },
    information::{
        CounterReading, DoublePoint, NormalizedValue, OutputCircuits, ProtectionEvent,
        ProtectionQuality, QualityDescriptor, SinglePoint, StartEvents, StepPosition,
    },
    time::{Elapsed, Full, Partial, Source},
};
use std::iter::FusedIterator;

/// Monitoring admission never substitutes another type, time layout or object count.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// The identity is outside the supported monitoring catalogue.
    #[error("IEC104 type {0:?} is not a monitoring object")]
    Type(TypeId),
    /// The complete identifier, address sequence or payload shape is invalid.
    #[error(transparent)]
    Asdu(#[from] AsduError),
    /// An object value or time belongs to a different ASDU format.
    #[error("IEC104 object value or time does not match {0:?}")]
    Object(TypeId),
    /// A caller-owned output buffer is too small; no output bytes were changed.
    #[error("IEC104 output requires {required} bytes but only {available} are available")]
    Buffer { required: usize, available: usize },
}

/// Protocol values retain all source descriptors; packed status and change masks are distinct.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Single(SinglePoint),
    Double(DoublePoint),
    Step {
        position: StepPosition,
        quality: QualityDescriptor,
    },
    Bitstring {
        bits: u32,
        quality: QualityDescriptor,
    },
    Normalized {
        value: NormalizedValue,
        quality: Option<QualityDescriptor>,
    },
    Scaled {
        value: i16,
        quality: QualityDescriptor,
    },
    /// Raw IEEE754 bits preserve NaN payloads and signed zero without normalization.
    ShortFloat {
        bits: u32,
        quality: QualityDescriptor,
    },
    Integrated(CounterReading),
    ProtectionSingle {
        event: ProtectionEvent,
        elapsed: Elapsed,
    },
    ProtectionStart {
        events: StartEvents,
        quality: ProtectionQuality,
        elapsed: Elapsed,
    },
    ProtectionOutput {
        circuits: OutputCircuits,
        quality: ProtectionQuality,
        elapsed: Elapsed,
    },
    PackedStatus {
        status: u16,
        changed: u16,
        quality: QualityDescriptor,
    },
}

/// One native object has a complete IOA and explicit source time, independent of gateway point IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object {
    pub address: Address,
    pub value: Value,
    pub time: Option<Source>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Base {
    Single,
    Double,
    Step,
    Bitstring,
    Normalized,
    NormalizedWithoutQuality,
    Scaled,
    ShortFloat,
    Integrated,
    ProtectionSingle,
    ProtectionStart,
    ProtectionOutput,
    PackedStatus,
}

impl Base {
    /// Width excludes IOA and timestamp; every monitoring layout has one semantic owner.
    fn bytes(self) -> usize {
        match self {
            Self::Single | Self::Double => 1,
            Self::Step | Self::NormalizedWithoutQuality => 2,
            Self::Normalized | Self::Scaled | Self::ProtectionSingle => 3,
            Self::ProtectionStart | Self::ProtectionOutput => 4,
            Self::Bitstring | Self::ShortFloat | Self::Integrated | Self::PackedStatus => 5,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Timestamp {
    None,
    Partial,
    Full,
}

impl Timestamp {
    fn bytes(self) -> usize {
        match self {
            Self::None => 0,
            Self::Partial => 3,
            Self::Full => 7,
        }
    }
    fn matches(self, time: Option<Source>) -> bool {
        matches!(
            (self, time),
            (Self::None, None)
                | (Self::Partial, Some(Source::Partial(_)))
                | (Self::Full, Some(Source::Full(_)))
        )
    }
}

/// Internal format selection keeps type, value shape and time width inseparable.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Format {
    base: Base,
    time: Timestamp,
}

impl TryFrom<TypeId> for Format {
    type Error = Error;
    fn try_from(value: TypeId) -> Result<Self, Self::Error> {
        let (base, time) = match value {
            TypeId::M_SP_NA_1 => (Base::Single, Timestamp::None),
            TypeId::M_SP_TA_1 => (Base::Single, Timestamp::Partial),
            TypeId::M_SP_TB_1 => (Base::Single, Timestamp::Full),
            TypeId::M_DP_NA_1 => (Base::Double, Timestamp::None),
            TypeId::M_DP_TA_1 => (Base::Double, Timestamp::Partial),
            TypeId::M_DP_TB_1 => (Base::Double, Timestamp::Full),
            TypeId::M_ST_NA_1 => (Base::Step, Timestamp::None),
            TypeId::M_ST_TA_1 => (Base::Step, Timestamp::Partial),
            TypeId::M_ST_TB_1 => (Base::Step, Timestamp::Full),
            TypeId::M_BO_NA_1 => (Base::Bitstring, Timestamp::None),
            TypeId::M_BO_TA_1 => (Base::Bitstring, Timestamp::Partial),
            TypeId::M_BO_TB_1 => (Base::Bitstring, Timestamp::Full),
            TypeId::M_ME_NA_1 => (Base::Normalized, Timestamp::None),
            TypeId::M_ME_TA_1 => (Base::Normalized, Timestamp::Partial),
            TypeId::M_ME_TD_1 => (Base::Normalized, Timestamp::Full),
            TypeId::M_ME_ND_1 => (Base::NormalizedWithoutQuality, Timestamp::None),
            TypeId::M_ME_NB_1 => (Base::Scaled, Timestamp::None),
            TypeId::M_ME_TB_1 => (Base::Scaled, Timestamp::Partial),
            TypeId::M_ME_TE_1 => (Base::Scaled, Timestamp::Full),
            TypeId::M_ME_NC_1 => (Base::ShortFloat, Timestamp::None),
            TypeId::M_ME_TC_1 => (Base::ShortFloat, Timestamp::Partial),
            TypeId::M_ME_TF_1 => (Base::ShortFloat, Timestamp::Full),
            TypeId::M_IT_NA_1 => (Base::Integrated, Timestamp::None),
            TypeId::M_IT_TA_1 => (Base::Integrated, Timestamp::Partial),
            TypeId::M_IT_TB_1 => (Base::Integrated, Timestamp::Full),
            TypeId::M_EP_TA_1 => (Base::ProtectionSingle, Timestamp::Partial),
            TypeId::M_EP_TD_1 => (Base::ProtectionSingle, Timestamp::Full),
            TypeId::M_EP_TB_1 => (Base::ProtectionStart, Timestamp::Partial),
            TypeId::M_EP_TE_1 => (Base::ProtectionStart, Timestamp::Full),
            TypeId::M_EP_TC_1 => (Base::ProtectionOutput, Timestamp::Partial),
            TypeId::M_EP_TF_1 => (Base::ProtectionOutput, Timestamp::Full),
            TypeId::M_PS_NA_1 => (Base::PackedStatus, Timestamp::None),
            _ => return Err(Error::Type(value)),
        };
        Ok(Self { base, time })
    }
}

impl Format {
    pub(crate) fn bytes(self) -> usize {
        self.base.bytes() + self.time.bytes()
    }

    /// The validated iterator provides exactly this format's complete element width.
    fn decode(self, element: &[u8]) -> (Value, Option<Source>) {
        let word = || i16::from_le_bytes([element[0], element[1]]);
        let dword = || u32::from_le_bytes([element[0], element[1], element[2], element[3]]);
        let value = match self.base {
            Base::Single => Value::Single(SinglePoint::from(element[0])),
            Base::Double => Value::Double(DoublePoint::from(element[0])),
            Base::Step => Value::Step {
                position: StepPosition::from(element[0]),
                quality: QualityDescriptor::from(element[1]),
            },
            Base::Bitstring => Value::Bitstring {
                bits: dword(),
                quality: QualityDescriptor::from(element[4]),
            },
            Base::Normalized | Base::NormalizedWithoutQuality => Value::Normalized {
                value: NormalizedValue::from(word()),
                quality: if self.base == Base::Normalized {
                    Some(QualityDescriptor::from(element[2]))
                } else {
                    None
                },
            },
            Base::Scaled => Value::Scaled {
                value: word(),
                quality: QualityDescriptor::from(element[2]),
            },
            Base::ShortFloat => Value::ShortFloat {
                bits: dword(),
                quality: QualityDescriptor::from(element[4]),
            },
            Base::Integrated => Value::Integrated(CounterReading::from([
                element[0], element[1], element[2], element[3], element[4],
            ])),
            Base::ProtectionSingle => Value::ProtectionSingle {
                event: ProtectionEvent::from(element[0]),
                elapsed: Elapsed::from(u16::from_le_bytes([element[1], element[2]])),
            },
            Base::ProtectionStart => Value::ProtectionStart {
                events: StartEvents::from(element[0]),
                quality: ProtectionQuality::from(element[1]),
                elapsed: Elapsed::from(u16::from_le_bytes([element[2], element[3]])),
            },
            Base::ProtectionOutput => Value::ProtectionOutput {
                circuits: OutputCircuits::from(element[0]),
                quality: ProtectionQuality::from(element[1]),
                elapsed: Elapsed::from(u16::from_le_bytes([element[2], element[3]])),
            },
            Base::PackedStatus => Value::PackedStatus {
                status: u16::from_le_bytes([element[0], element[1]]),
                changed: u16::from_le_bytes([element[2], element[3]]),
                quality: QualityDescriptor::from(element[4]),
            },
        };
        let time = &element[self.base.bytes()..];
        let time = match self.time {
            Timestamp::None => None,
            Timestamp::Partial => Some(Source::Partial(Partial::from([time[0], time[1], time[2]]))),
            Timestamp::Full => Some(Source::Full(Full::from([
                time[0], time[1], time[2], time[3], time[4], time[5], time[6],
            ]))),
        };
        (value, time)
    }
}

impl Value {
    fn base(self) -> Base {
        match self {
            Self::Single(_) => Base::Single,
            Self::Double(_) => Base::Double,
            Self::Step { .. } => Base::Step,
            Self::Bitstring { .. } => Base::Bitstring,
            Self::Normalized { quality, .. } => {
                if quality.is_some() {
                    Base::Normalized
                } else {
                    Base::NormalizedWithoutQuality
                }
            }
            Self::Scaled { .. } => Base::Scaled,
            Self::ShortFloat { .. } => Base::ShortFloat,
            Self::Integrated(_) => Base::Integrated,
            Self::ProtectionSingle { .. } => Base::ProtectionSingle,
            Self::ProtectionStart { .. } => Base::ProtectionStart,
            Self::ProtectionOutput { .. } => Base::ProtectionOutput,
            Self::PackedStatus { .. } => Base::PackedStatus,
        }
    }

    /// All value/time/width checks precede writes in Encoding::write.
    fn write(self, output: &mut [u8]) {
        match self {
            Self::Single(value) => output[0] = u8::from(value),
            Self::Double(value) => output[0] = u8::from(value),
            Self::Step { position, quality } => {
                output[0] = u8::from(position);
                output[1] = u8::from(quality);
            }
            Self::Bitstring { bits, quality } | Self::ShortFloat { bits, quality } => {
                output[..4].copy_from_slice(&bits.to_le_bytes());
                output[4] = u8::from(quality);
            }
            Self::Normalized { value, quality } => {
                output[..2].copy_from_slice(&i16::from(value).to_le_bytes());
                if let Some(quality) = quality {
                    output[2] = u8::from(quality);
                }
            }
            Self::Scaled { value, quality } => {
                output[..2].copy_from_slice(&value.to_le_bytes());
                output[2] = u8::from(quality);
            }
            Self::Integrated(value) => output.copy_from_slice(&<[u8; 5]>::from(value)),
            Self::ProtectionSingle { event, elapsed } => {
                output[0] = u8::from(event);
                output[1..3].copy_from_slice(&<[u8; 2]>::from(elapsed));
            }
            Self::ProtectionStart {
                events,
                quality,
                elapsed,
            } => {
                output[0] = u8::from(events);
                output[1] = u8::from(quality);
                output[2..4].copy_from_slice(&<[u8; 2]>::from(elapsed));
            }
            Self::ProtectionOutput {
                circuits,
                quality,
                elapsed,
            } => {
                output[0] = u8::from(circuits);
                output[1] = u8::from(quality);
                output[2..4].copy_from_slice(&<[u8; 2]>::from(elapsed));
            }
            Self::PackedStatus {
                status,
                changed,
                quality,
            } => {
                output[..2].copy_from_slice(&status.to_le_bytes());
                output[2..4].copy_from_slice(&changed.to_le_bytes());
                output[4] = u8::from(quality);
            }
        }
    }
}

/// Immutable admission proves the entire payload shape and inferred final IOA before iteration.
#[derive(Clone, Copy, Debug)]
pub struct Message<'a> {
    payload: FixedPayload<'a>,
    format: Format,
}
impl<'a> TryFrom<(Identifier, &'a [u8])> for Message<'a> {
    type Error = Error;
    fn try_from((identifier, payload): (Identifier, &'a [u8])) -> Result<Self, Self::Error> {
        Ok(Self {
            format: Format::try_from(identifier.type_id)?,
            payload: FixedPayload::try_from((identifier, payload))?,
        })
    }
}

/// Native monitoring values decode from the one fully admitted fixed address iterator.
pub struct Objects<'a> {
    elements: Elements<'a>,
    format: Format,
}
impl<'a> IntoIterator for Message<'a> {
    type Item = Object;
    type IntoIter = Objects<'a>;
    fn into_iter(self) -> Self::IntoIter {
        Objects {
            elements: self.payload.into_iter(),
            format: self.format,
        }
    }
}
impl Iterator for Objects<'_> {
    type Item = Object;
    fn next(&mut self) -> Option<Self::Item> {
        self.elements.next().map(|element| {
            let (value, time) = self.format.decode(element.data);
            Object {
                address: element.address,
                value,
                time,
            }
        })
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.elements.size_hint()
    }
}
impl ExactSizeIterator for Objects<'_> {}
impl FusedIterator for Objects<'_> {}

/// Explicit protocol-native values are validated together before any caller-owned output changes.
pub struct Encoding<'a> {
    pub identifier: Identifier,
    pub objects: &'a [Object],
}

impl Encoding<'_> {
    /// Encode one complete ASDU under the supplied count, byte, address and time envelope.
    /// Failure leaves the entire destination unchanged; no timestamp or quality is synthesized.
    pub fn write(self, output: &mut [u8]) -> Result<usize, Error> {
        let format = Format::try_from(self.identifier.type_id)?;
        self.identifier
            .variable
            .validate_addresses(self.objects.iter().map(|object| object.address))?;
        let required = IDENTIFIER_BYTES + self.identifier.payload_bytes()?;
        if output.len() < required {
            return Err(Error::Buffer {
                required,
                available: output.len(),
            });
        }
        for object in self.objects {
            if object.value.base() != format.base || !format.time.matches(object.time) {
                return Err(Error::Object(self.identifier.type_id));
            }
        }
        output[..IDENTIFIER_BYTES]
            .copy_from_slice(&<[u8; IDENTIFIER_BYTES]>::from(self.identifier));
        let mut offset = IDENTIFIER_BYTES;
        for (index, object) in self.objects.iter().enumerate() {
            if !self.identifier.variable.sequence() || index == 0 {
                output[offset..offset + 3].copy_from_slice(&<[u8; 3]>::from(object.address));
                offset += 3;
            }
            let end = offset + format.base.bytes();
            object.value.write(&mut output[offset..end]);
            offset = end;
            match object.time {
                None => {}
                Some(Source::Partial(time)) => {
                    output[offset..offset + 3].copy_from_slice(&<[u8; 3]>::from(time));
                    offset += 3;
                }
                Some(Source::Full(time)) => {
                    output[offset..offset + 7].copy_from_slice(&<[u8; 7]>::from(time));
                    offset += 7;
                }
            }
        }
        Ok(required)
    }
}
