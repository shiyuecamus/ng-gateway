//! Verified remote type trees and explicit observation mapping. No value cache.
use crate::{
    config::{config_error, Limits, PathStep},
    model::Point,
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    sample::{
        time::SourceTimeStatus, Freshness, PointSample, QualityValidity, RawQuality, SampleOrigin,
        SourceQuality, TimeQuality,
    },
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    southward::codec::ValueCodec,
};
use ng_proto_iec61850::{
    asn1::BitStringValue,
    ber::BitString,
    mms::{
        data::{BinaryTime, Data, FloatingPoint},
        model::{Shape, Step},
    },
};
use std::{alloc::Layout, mem, sync::Arc};

/// One report slot's selected view into a shared, association-verified base type.
pub(crate) struct MemberType {
    /// Large immutable type graph is owned across report tasks and shared by all selectors.
    root: Arc<Shape>,
    /// Verified numeric cursor; no names, scans or allocations on report ingress.
    selection: Box<[usize]>,
}

impl MemberType {
    /// Validate the concrete selection and charge its descriptor before allocation.
    pub fn new(
        root: Arc<Shape>,
        path: &[PathStep],
        limits: &Limits,
        charged: &mut usize,
    ) -> DriverResult<Self> {
        charge(
            charged,
            std::mem::size_of::<Self>()
                .checked_add(
                    path.len()
                        .checked_mul(std::mem::size_of::<usize>())
                        .ok_or_else(|| config_error("member type cursor byte charge overflow"))?,
                )
                .ok_or_else(|| config_error("member type cursor byte charge overflow"))?,
            limits.max_schema_bytes,
        )?;
        let (selection, _) = root
            .path(path.iter().map(Step::from))
            .map_err(|cause| config_error(cause.to_string()))?;
        Ok(Self {
            root,
            selection: selection.into_boxed_slice(),
        })
    }

    /// Borrow the actual selected type; a forged/inconsistent cursor is an explicit failure.
    pub fn shape(&self) -> DriverResult<&Shape> {
        self.root
            .at(&self.selection)
            .map_err(|cause| config_error(cause.to_string()))
    }
}

/// Gateway scalar conversion boundary over the canonical protocol-owned type.
pub(crate) struct ScalarCodec<'a> {
    pub shape: &'a Shape,
}
impl ScalarCodec<'_> {
    pub(crate) fn check_type(&self, typ: DataType) -> DriverResult<()> {
        let signed = match typ {
            DataType::Int8 => Some(8),
            DataType::Int16 => Some(16),
            DataType::Int32 => Some(32),
            DataType::Int64 => Some(64),
            DataType::Int128 => Some(128),
            _ => None,
        };
        let unsigned = match typ {
            DataType::UInt8 => Some(8),
            DataType::UInt16 => Some(16),
            DataType::UInt32 => Some(32),
            DataType::UInt64 => Some(64),
            _ => None,
        };
        let valid = match self.shape {
            Shape::Signed(bits) => signed.is_some_and(|width| width >= *bits),
            Shape::Unsigned(bits) => unsigned.is_some_and(|width| width >= *bits),
            Shape::Boolean => typ == DataType::Boolean,
            Shape::Float32 => typ == DataType::Float32,
            Shape::Float64 => typ == DataType::Float64,
            Shape::Visible(_) | Shape::Utf8(_) => typ == DataType::String,
            Shape::Octets(_) | Shape::Bits(_) | Shape::BinaryTime(_) => typ == DataType::Binary,
            Shape::Utc => typ == DataType::Timestamp,
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(config_error(format!(
                "Configured {typ:?} cannot losslessly represent selected remote type {}",
                self.shape.kind()
            )))
        }
    }

    /// Accept only scalar values that the gateway can encode without inventing IEC fields.
    pub(crate) fn check_writable_type(&self, typ: DataType) -> DriverResult<()> {
        match self.shape {
            Shape::Boolean
            | Shape::Bits(_)
            | Shape::Signed(_)
            | Shape::Unsigned(_)
            | Shape::Float32
            | Shape::Float64
            | Shape::Octets(_)
            | Shape::Visible(_)
            | Shape::Utf8(_)
            | Shape::BinaryTime(_) => self.check_type(typ),
            Shape::Utc if typ == DataType::Binary => Ok(()),
            _ => Err(config_error(format!(
                "MMS parameter type {} cannot be represented as an exact writable {typ:?}",
                self.shape.kind()
            ))),
        }
    }

    /// Build one MMS value from the already transformed wire value.
    pub(crate) fn encode_write<'a>(&self, value: &'a NGValue) -> DriverResult<Data<'a>> {
        self.check_writable_type(value.data_type())?;
        let encoded = match (self.shape, value) {
            (Shape::Boolean, NGValue::Boolean(value)) => Data::Boolean(*value),
            (Shape::Signed(_), NGValue::Int8(value)) => Data::Integer(i128::from(*value)),
            (Shape::Signed(_), NGValue::Int16(value)) => Data::Integer(i128::from(*value)),
            (Shape::Signed(_), NGValue::Int32(value)) => Data::Integer(i128::from(*value)),
            (Shape::Signed(_), NGValue::Int64(value)) => Data::Integer(i128::from(*value)),
            (Shape::Signed(_), NGValue::Int128(value)) => Data::Integer(*value),
            (Shape::Unsigned(_), NGValue::UInt8(value)) => Data::Unsigned(u128::from(*value)),
            (Shape::Unsigned(_), NGValue::UInt16(value)) => Data::Unsigned(u128::from(*value)),
            (Shape::Unsigned(_), NGValue::UInt32(value)) => Data::Unsigned(u128::from(*value)),
            (Shape::Unsigned(_), NGValue::UInt64(value)) => Data::Unsigned(u128::from(*value)),
            (Shape::Float32, NGValue::Float32(value)) if value.is_finite() => {
                Data::Float(FloatingPoint::from(*value))
            }
            (Shape::Float64, NGValue::Float64(value)) if value.is_finite() => {
                Data::Float(FloatingPoint::from(*value))
            }
            (Shape::Octets(_), NGValue::Binary(value)) => Data::OctetString(value.as_ref().into()),
            (Shape::Bits(_), NGValue::Binary(value)) if !value.is_empty() => {
                let bits = BitString::new(value[0], &value[1..])
                    .map_err(|cause| config_error(cause.to_string()))?;
                let mask = (1u8 << bits.unused_bits()) - 1;
                if bits.bytes().last().is_some_and(|last| last & mask != 0) {
                    return Err(config_error("MMS bit string has nonzero unused tail bits"));
                }
                Data::BitString(bits.into())
            }
            (Shape::Visible(_), NGValue::String(value))
                if value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) =>
            {
                Data::VisibleString(value.as_ref().into())
            }
            (Shape::Utf8(_), NGValue::String(value)) => Data::MmsString(value.as_ref().into()),
            (Shape::BinaryTime(false), NGValue::Binary(value)) if value.len() == 4 => {
                check_binary_time(value)?;
                Data::BinaryTime(BinaryTime::TimeOnly(
                    value[..4]
                        .try_into()
                        .map_err(|_| config_error("MMS TimeOfDay requires four octets"))?,
                ))
            }
            (Shape::BinaryTime(true), NGValue::Binary(value)) if value.len() == 6 => {
                check_binary_time(value)?;
                Data::BinaryTime(BinaryTime::TimeAndDate(value[..6].try_into().map_err(
                    |_| config_error("MMS TimeOfDay with date requires six octets"),
                )?))
            }
            (Shape::Utc, NGValue::Binary(value)) if value.len() == 8 => Data::UtcTime(
                value[..8]
                    .try_into()
                    .map_err(|_| config_error("IEC UTC time requires eight exact octets"))?,
            ),
            _ => {
                return Err(config_error(
                    "MMS parameter value differs from its verified scalar type",
                ))
            }
        };
        self.shape
            .validate(&encoded)
            .map_err(|cause| DriverError::CodecError(cause.to_string()))?;
        Ok(encoded)
    }
}
fn charge(used: &mut usize, bytes: usize, limit: usize) -> DriverResult<()> {
    let next = used
        .checked_add(bytes)
        .ok_or_else(|| config_error("schema byte budget overflow"))?;
    if next > limit {
        return Err(config_error(
            "Remote type catalog exceeds schema byte budget",
        ));
    }
    *used = next;
    Ok(())
}
fn check_binary_time(value: &[u8]) -> DriverResult<()> {
    let millis = value
        .get(..4)
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map(u32::from_be_bytes)
        .ok_or_else(|| config_error("MMS BinaryTime lacks milliseconds of day"))?;
    if millis >= 86_400_000 {
        return Err(config_error("MMS BinaryTime exceeds one day"));
    }
    Ok(())
}
fn bit_len(bits: &BitStringValue<'_>) -> DriverResult<usize> {
    Ok(bits
        .as_bits()
        .map_err(|error| config_error(error.to_string()))?
        .len())
}

#[derive(Debug)]
pub(crate) struct Mapping {
    pub value: Vec<usize>,
    pub quality: Option<Vec<usize>>,
    pub time: Option<Vec<usize>>,
}
impl Mapping {
    pub fn new(shape: &Shape, point: &Point) -> DriverResult<Self> {
        let (value, typ) = shape
            .path(point.config.value_path.iter().map(Step::from))
            .map_err(|cause| config_error(cause.to_string()))?;
        ScalarCodec { shape: typ }.check_type(point.data_type)?;
        let quality = point
            .config
            .quality_path
            .as_ref()
            .map(|path| {
                let (path, shape) = shape
                    .path(path.iter().map(Step::from))
                    .map_err(|cause| config_error(cause.to_string()))?;
                if !matches!(shape,Shape::Bits(size) if matches!(size.unsigned_abs(),13|14)) {
                    return Err(config_error(
                        "qualityPath must select an actual 13/14-bit IEC quality field",
                    ));
                }
                Ok(path)
            })
            .transpose()?;
        let time = point
            .config
            .time_path
            .as_ref()
            .map(|path| {
                let (path, shape) = shape
                    .path(path.iter().map(Step::from))
                    .map_err(|cause| config_error(cause.to_string()))?;
                if !matches!(shape, Shape::Utc) {
                    return Err(config_error(
                        "timePath must select an actual MMS UTC-time field",
                    ));
                }
                Ok(path)
            })
            .transpose()?;
        Ok(Self {
            value,
            quality,
            time,
        })
    }
    /// Admit the host value, source identity and raw evidence before projection.
    /// No data means a freshness-only replacement after a native service failure.
    pub fn heap_bytes(&self, point: &Point, data: Option<&Data<'_>>) -> DriverResult<usize> {
        let arc_bytes = |length| {
            Layout::new::<[usize; 2]>()
                .extend(Layout::array::<u8>(length).ok()?)
                .ok()
                .map(|(layout, _)| layout.pad_to_align().size())
        };
        let mut total = arc_bytes(point.source_id.len())
            .ok_or_else(|| config_error("source identity layout overflow"))?;
        let Some(data) = data else {
            return Ok(total);
        };
        let value = match at(data, &self.value)? {
            Data::VisibleString(value) | Data::MmsString(value) => {
                arc_bytes(value.len()).ok_or_else(|| config_error("text layout overflow"))?
            }
            value @ (Data::OctetString(_)
            | Data::BitString(_)
            | Data::BinaryTime(_)
            | Data::UtcTime(_)) => {
                let length = match value {
                    Data::OctetString(value) => value.len(),
                    Data::BitString(value) => {
                        value
                            .as_bits()
                            .map_err(|cause| config_error(cause.to_string()))?
                            .bytes()
                            .len()
                            + 1
                    }
                    Data::BinaryTime(BinaryTime::TimeOnly(_)) => 4,
                    Data::BinaryTime(BinaryTime::TimeAndDate(_)) => 6,
                    Data::UtcTime(_) if point.data_type == DataType::Binary => 8,
                    _ => 0,
                };
                if length == 0 {
                    0
                } else {
                    length
                        .checked_mul(2)
                        .and_then(|bytes| bytes.checked_add(4 * mem::size_of::<usize>()))
                        .ok_or_else(|| config_error("binary layout overflow"))?
                }
            }
            _ => 0,
        };
        total = total
            .checked_add(value)
            .ok_or_else(|| config_error("sample layout overflow"))?;
        for (path, protocol, raw_bytes) in [
            (self.quality.as_ref(), "iec61850.quality", 2),
            (self.time.as_ref(), "iec61850.timeQuality", 1),
        ] {
            if path.is_some() {
                total = total
                    .checked_add(
                        arc_bytes(protocol.len())
                            .ok_or_else(|| config_error("quality protocol layout overflow"))?,
                    )
                    .and_then(|bytes| bytes.checked_add(arc_bytes(raw_bytes)?))
                    .ok_or_else(|| config_error("quality aggregate layout overflow"))?;
            }
        }
        Ok(total)
    }

    pub fn sample(
        &self,
        point: &Point,
        data: &Data<'_>,
        received: DateTime<Utc>,
        generation: IngressGeneration,
        point_key: Arc<str>,
    ) -> DriverResult<PointSample> {
        let value = sample_value(point, at(data, &self.value)?)?;
        let mut sample = PointSample::observed(point.id, point_key, value, received);
        sample.origin = origin(point, generation, None);
        sample.source_time_status = SourceTimeStatus::NotBound;
        if let Some(path) = &self.quality {
            sample.source_quality = source_quality(at(data, path)?)?;
        }
        if let Some(path) = &self.time {
            let (time, quality) = source_time(at(data, path)?)?;
            sample.source_time = Some(time);
            sample.source_time_status = SourceTimeStatus::Provided;
            sample.time_quality = Some(quality);
        }
        Ok(sample)
    }
}
pub(crate) fn at<'a, 'b>(mut value: &'a Data<'b>, path: &[usize]) -> DriverResult<&'a Data<'b>> {
    for index in path {
        value = match value {
            Data::Array(items) | Data::Structure(items) => items
                .get(*index)
                .ok_or_else(|| config_error("Read value lacks verified component"))?,
            _ => return Err(config_error("Read traversal encountered scalar")),
        };
    }
    Ok(value)
}
pub(crate) fn sample_value(point: &Point, data: &Data<'_>) -> DriverResult<NGValue> {
    let wire = scalar(data, point.data_type)?;
    ValueCodec::wire_to_logical_value(
        &wire,
        point.data_type,
        point.transform.resolve_logical_datatype(point.data_type),
        &point.transform,
    )
}
pub(crate) fn source_quality(data: &Data<'_>) -> DriverResult<SourceQuality> {
    let Data::BitString(value) = data else {
        return Err(config_error("quality field changed type"));
    };
    let len = bit_len(value)?;
    let bits = value
        .as_bits()
        .map_err(|error| config_error(error.to_string()))?;
    if len > 14 {
        return Err(config_error("quality field exceeds 14 bits"));
    }
    // A variable bit-string may omit trailing fields. Padding does not
    // supply a missing validity bit; preserve short raw data as Unknown.
    let validity = if len < 2 {
        QualityValidity::Unknown
    } else {
        match bits.bytes()[0] >> 6 {
            0 => QualityValidity::Good,
            1 => QualityValidity::Invalid,
            2 => QualityValidity::Unknown,
            3 => QualityValidity::Questionable,
            _ => return Err(config_error("invalid quality bits")),
        }
    };
    Ok(SourceQuality {
        test: if len >= 12 {
            Some(bits.bytes()[1] & 0x10 != 0)
        } else {
            None
        },
        validity,
        raw: Some(RawQuality {
            protocol: Arc::from("iec61850.quality"),
            bytes: Arc::from(bits.bytes()),
            bit_len: u16::try_from(len).map_err(|_| config_error("quality length overflow"))?,
        }),
    })
}
pub(crate) fn source_time(data: &Data<'_>) -> DriverResult<(DateTime<Utc>, TimeQuality)> {
    let Data::UtcTime(bytes) = data else {
        return Err(config_error("timestamp field changed type"));
    };
    let flags = bytes[7];
    Ok((
        timestamp(bytes)?,
        TimeQuality {
            validity: QualityValidity::Unknown,
            summer_time: None,
            substituted: None,
            clock_failure: Some(flags & 0x40 != 0),
            clock_not_synchronized: Some(flags & 0x20 != 0),
            leap_seconds_known: Some(flags & 0x80 != 0),
            accuracy: Some(flags & 0x1f),
            raw: Some(RawQuality {
                protocol: Arc::from("iec61850.timeQuality"),
                bytes: Arc::from([flags]),
                bit_len: 8,
            }),
        },
    ))
}
pub(crate) fn scalar(value: &Data<'_>, typ: DataType) -> DriverResult<NGValue> {
    let invalid =
        || DriverError::CodecError("Read scalar does not fit configured exact type".into());
    Ok(match (value, typ) {
        (Data::Boolean(v), DataType::Boolean) => NGValue::Boolean(*v),
        (Data::Integer(v), DataType::Int8) => {
            NGValue::Int8(i8::try_from(*v).map_err(|_| invalid())?)
        }
        (Data::Integer(v), DataType::Int16) => {
            NGValue::Int16(i16::try_from(*v).map_err(|_| invalid())?)
        }
        (Data::Integer(v), DataType::Int32) => {
            NGValue::Int32(i32::try_from(*v).map_err(|_| invalid())?)
        }
        (Data::Integer(v), DataType::Int64) => {
            NGValue::Int64(i64::try_from(*v).map_err(|_| invalid())?)
        }
        (Data::Integer(v), DataType::Int128) => NGValue::Int128(*v),
        (Data::Unsigned(v), DataType::UInt8) => {
            NGValue::UInt8(u8::try_from(*v).map_err(|_| invalid())?)
        }
        (Data::Unsigned(v), DataType::UInt16) => {
            NGValue::UInt16(u16::try_from(*v).map_err(|_| invalid())?)
        }
        (Data::Unsigned(v), DataType::UInt32) => {
            NGValue::UInt32(u32::try_from(*v).map_err(|_| invalid())?)
        }
        (Data::Unsigned(v), DataType::UInt64) => {
            NGValue::UInt64(u64::try_from(*v).map_err(|_| invalid())?)
        }
        (Data::Float(FloatingPoint::Binary32(v)), DataType::Float32)
            if f32::from_bits(*v).is_finite() =>
        {
            NGValue::Float32(f32::from_bits(*v))
        }
        (Data::Float(FloatingPoint::Binary64(v)), DataType::Float64)
            if f64::from_bits(*v).is_finite() =>
        {
            NGValue::Float64(f64::from_bits(*v))
        }
        (Data::OctetString(v), DataType::Binary) => {
            NGValue::Binary(ng_gateway_models::value::binary::BinaryValue::from(&v[..]))
        }
        (Data::BitString(v), DataType::Binary) => {
            let bits = v
                .as_bits()
                .map_err(|error| config_error(error.to_string()))?;
            let mut bytes = Vec::with_capacity(bits.bytes().len() + 1);
            bytes.push(bits.unused_bits());
            bytes.extend_from_slice(bits.bytes());
            NGValue::Binary(bytes.into())
        }
        (Data::BinaryTime(BinaryTime::TimeOnly(v)), DataType::Binary) => {
            NGValue::Binary(ng_gateway_models::value::binary::BinaryValue::from(v))
        }
        (Data::BinaryTime(BinaryTime::TimeAndDate(v)), DataType::Binary) => {
            NGValue::Binary(ng_gateway_models::value::binary::BinaryValue::from(v))
        }
        (Data::VisibleString(v) | Data::MmsString(v), DataType::String) => {
            NGValue::String(Arc::from(v.as_ref()))
        }
        (Data::UtcTime(v), DataType::Timestamp) => {
            NGValue::Timestamp(timestamp(v)?.timestamp_millis())
        }
        _ => return Err(invalid()),
    })
}
fn timestamp(value: &[u8; 8]) -> DriverResult<DateTime<Utc>> {
    let seconds = u32::from_be_bytes([value[0], value[1], value[2], value[3]]);
    let fraction = u32::from_be_bytes([0, value[4], value[5], value[6]]);
    let nanos = (u64::from(fraction) * 1_000_000_000) >> 24;
    DateTime::from_timestamp(
        i64::from(seconds),
        u32::try_from(nanos).map_err(|_| config_error("fraction overflow"))?,
    )
    .ok_or_else(|| config_error("UTC timestamp is out of range"))
}
/// MMS six-octet BinaryTime is day count since 1984-01-01 plus milliseconds of day.
pub(crate) fn report_time_of_entry(value: [u8; 6]) -> DriverResult<DateTime<Utc>> {
    const EPOCH_MS: i64 = 441_763_200_000;
    const DAY_MS: i64 = 86_400_000;
    let millis = i64::from(u32::from_be_bytes([value[0], value[1], value[2], value[3]]));
    if millis >= DAY_MS {
        return Err(config_error("MMS BinaryTime exceeds one day"));
    }
    let days = i64::from(u16::from_be_bytes([value[4], value[5]]));
    let unix_ms = days
        .checked_mul(DAY_MS)
        .and_then(|offset| offset.checked_add(EPOCH_MS))
        .and_then(|offset| offset.checked_add(millis))
        .ok_or_else(|| config_error("MMS BinaryTime timestamp overflow"))?;
    DateTime::from_timestamp_millis(unix_ms)
        .ok_or_else(|| config_error("MMS BinaryTime timestamp is out of range"))
}
pub(crate) fn origin(
    point: &Point,
    generation: IngressGeneration,
    source_epoch: Option<u64>,
) -> SampleOrigin {
    SampleOrigin {
        source_id: Some(Arc::clone(&point.source_id)),
        config_epoch: Some(generation.config_epoch),
        session_epoch: Some(generation.session_epoch),
        source_epoch,
    }
}
pub(crate) fn stale(
    point: &Point,
    generation: IngressGeneration,
    point_key: Arc<str>,
) -> PointSample {
    let mut sample = PointSample::uninitialized(point.id, point_key, Utc::now());
    sample.freshness = Freshness::Stale;
    sample.origin = origin(point, generation, None);
    sample
}
