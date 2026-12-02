//! Exact native-field to SDK projection; unit normalization and explicit timezone stay here.

use crate::types::Cjt188Point;
use ng_gateway_models::{
    sample::{
        time::SourceTimeStatus, Freshness, PointSample, QualityValidity, RawQuality,
        SampleUpdateKind,
    },
    value::{data_type::DataType, text::BoundedText, NGValue},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{codec::ValueCodec, RuntimePoint},
    transform::Transform,
};
use ng_proto_cjt188::{
    record::{Field, FixedUnit, Format, Observation, Value},
    value::State,
};
use std::{alloc::Layout, fmt::Write, mem, sync::Arc};

/// Borrowed original quality evidence; allocation occurs only inside the admitted factory.
#[derive(Clone, Copy)]
pub struct RawEvidence<'a> {
    /// Exact protocol owner of the original bits.
    pub protocol: &'static str,
    /// Validated original field bytes.
    pub bytes: &'a [u8],
    /// Meaningful original bit count.
    pub bit_len: u16,
}

impl RawEvidence<'_> {
    /// Complete two-Arc allocation layout.
    pub fn heap_bytes(&self) -> DriverResult<usize> {
        [self.protocol.len(), self.bytes.len()]
            .into_iter()
            .try_fold(0_usize, |sum, length| {
                let layout = Layout::new::<[usize; 2]>()
                    .extend(
                        Layout::array::<u8>(length)
                            .map_err(|_| invalid("quality layout overflow"))?,
                    )
                    .map_err(|_| invalid("quality Arc layout overflow"))?
                    .0
                    .pad_to_align();
                sum.checked_add(layout.size())
                    .ok_or_else(|| invalid("quality aggregate layout overflow"))
            })
    }
}

impl From<RawEvidence<'_>> for RawQuality {
    fn from(value: RawEvidence<'_>) -> Self {
        Self {
            protocol: Arc::from(value.protocol),
            bytes: Arc::from(value.bytes),
            bit_len: value.bit_len,
        }
    }
}

/// Native values carry only scalar or borrowed text material before byte admission.
enum PreparedWire<'a> {
    Scalar(NGValue),
    Text(&'a str),
    Binary([u8; 8]),
}

impl PreparedWire<'_> {
    /// Include temporary wire backing even when logical projection returns a scalar.
    fn heap_bytes(&self) -> DriverResult<usize> {
        match self {
            Self::Scalar(_) => Ok(0),
            Self::Text(value) => Layout::new::<[usize; 2]>()
                .extend(
                    Layout::array::<u8>(value.len())
                        .map_err(|_| invalid("text layout overflow"))?,
                )
                .map(|(layout, _)| layout.pad_to_align().size())
                .map_err(|_| invalid("text Arc layout overflow")),
            Self::Binary(_) => Ok(16 + 4 * mem::size_of::<usize>()),
        }
    }
}

impl From<PreparedWire<'_>> for NGValue {
    fn from(value: PreparedWire<'_>) -> Self {
        match value {
            PreparedWire::Scalar(value) => value,
            PreparedWire::Text(value) => Self::String(Arc::from(value)),
            PreparedWire::Binary(value) => {
                Self::Binary(ng_gateway_models::value::binary::BinaryValue::from(&value))
            }
        }
    }
}

/// One exact native field prepared without allocating its SDK value or quality evidence.
pub struct PreparedSample<'a> {
    /// Configured logical projection.
    point: &'a Cjt188Point,
    /// Native present value, or explicit unavailable/faulty evidence.
    wire: Option<PreparedWire<'a>>,
    /// Original receive time is independent of source-clock evidence.
    received_at: chrono::DateTime<chrono::Utc>,
    /// Original whole-field availability marker.
    availability: Option<(QualityValidity, RawEvidence<'a>)>,
}

impl<'a> PreparedSample<'a> {
    /// Signed i64 digits, decimal point and the maximum native BCD fraction width.
    pub const MAX_TEXT_BYTES: usize = 20 + 1 + 16;

    /// Prepare the complete native field before acquiring its output backing.
    pub fn new(
        point: &'a Cjt188Point,
        field: &'a Observation,
        received_at: chrono::DateTime<chrono::Utc>,
        utc_offset_minutes: Option<i16>,
        text: &'a mut BoundedText<{ PreparedSample::MAX_TEXT_BYTES }>,
    ) -> DriverResult<Self> {
        text.clear();
        let (wire, availability) = match field.state {
            State::Present(value) => (
                Some(PreparedWire::new(
                    point,
                    field.field,
                    value,
                    utc_offset_minutes,
                    text,
                )?),
                None,
            ),
            State::Unsupported | State::Faulty => (
                None,
                Some((
                    if matches!(field.state, State::Faulty) {
                        QualityValidity::Invalid
                    } else {
                        QualityValidity::Unknown
                    },
                    RawEvidence {
                        protocol: "cjt188:field-availability",
                        bytes: field.raw.as_ref(),
                        bit_len: u16::try_from(field.field.format.bytes() * 8)
                            .map_err(|_| invalid("availability bit length overflow"))?,
                    },
                )),
            ),
        };
        Ok(Self {
            point,
            wire,
            received_at,
            availability,
        })
    }

    /// Complete variable allocation layout before materializing the sample.
    pub fn heap_bytes(&self) -> DriverResult<usize> {
        let wire = self.wire.as_ref().map_or(Ok(0), PreparedWire::heap_bytes)?;
        wire.checked_add(
            self.availability
                .as_ref()
                .map_or(Ok(0), |(_, raw)| raw.heap_bytes())?,
        )
        .ok_or_else(|| invalid("sample aggregate layout overflow"))
    }

    /// Field markers already provide source quality and take precedence over companion ST.
    pub fn has_raw_quality(&self) -> bool {
        self.availability.is_some()
    }

    /// Allocate the prepared material under the caller's canonical point-key owner.
    pub fn materialize(self, point_key: Arc<str>) -> DriverResult<PointSample> {
        if point_key.as_ref() != self.point.key {
            return Err(invalid("canonical point key differs from configured field"));
        }
        let value = self
            .wire
            .map(|wire| {
                let wire = NGValue::from(wire);
                ValueCodec::wire_to_logical_value(
                    &wire,
                    self.point.wire_data_type(),
                    self.point.logical_data_type(),
                    &self.point.transform,
                )
            })
            .transpose()?;
        let mut sample = match value {
            Some(value) => PointSample::observed(self.point.id, point_key, value, self.received_at),
            None => {
                let mut sample =
                    PointSample::uninitialized(self.point.id, point_key, self.received_at);
                sample.update_kind = SampleUpdateKind::Observation;
                sample.received_time = Some(self.received_at);
                sample.source_time_status = SourceTimeStatus::NotProvided;
                sample.freshness = Freshness::Current;
                sample
            }
        };
        if let Some((validity, raw)) = self.availability {
            sample.source_quality.validity = validity;
            sample.source_quality.raw = Some(raw.into());
        }
        Ok(sample)
    }
}

/// Project one already admitted original record field without reparsing protocol bytes.
impl<'a> PreparedWire<'a> {
    /// Prepare one native field without constructing variable SDK backing.
    fn new(
        point: &Cjt188Point,
        field: Field,
        value: Value,
        utc_offset_minutes: Option<i16>,
        text: &'a mut BoundedText<{ PreparedSample::MAX_TEXT_BYTES }>,
    ) -> DriverResult<Self> {
        let wire = point.wire_data_type();
        let identity = Transform::default();
        let scalar = match value {
            Value::Decimal { number, unit } => {
                let scale = 10u64.pow(u32::from(number.decimals));
                let (numerator, denominator) = if let Some(unit) = unit {
                    unit.basis_factor()
                } else {
                    fixed_factor(field, point.unit.as_deref())?
                };
                let (target_numerator, target_denominator) =
                    if let (Some(unit), Some(target)) = (unit, point.unit.as_deref()) {
                        let target = target
                            .parse::<ng_proto_cjt188::value::Unit>()
                            .map_err(|error| invalid(&error.to_string()))?;
                        if target.dimension() != unit.dimension() {
                            return Err(invalid(
                                "engineering unit dimension conflicts with the native source",
                            ));
                        }
                        target.basis_factor()
                    } else {
                        (1, 1)
                    };
                let mantissa = i128::from(number.mantissa)
                    * i128::from(numerator)
                    * i128::from(target_denominator);
                let divisor =
                    i128::from(scale) * i128::from(denominator) * i128::from(target_numerator);
                if matches!(wire, DataType::Float32 | DataType::Float64) {
                    let value = mantissa as f64 / divisor as f64;
                    if wire == DataType::Float32 {
                        NGValue::Float32(value as f32)
                    } else {
                        NGValue::Float64(value)
                    }
                } else {
                    if mantissa % divisor != 0 {
                        return Err(invalid(
                            "fractional native quantity cannot be projected as an integer",
                        ));
                    }
                    let integer = i64::try_from(mantissa / divisor)
                        .map_err(|_| invalid("native normalized quantity exceeds integer range"))?;
                    if wire == DataType::String {
                        write!(text, "{integer}")
                            .map_err(|_| invalid("integer text exceeds native bound"))?;
                        return Ok(PreparedWire::Text(
                            <&str>::try_from(&*text)
                                .map_err(|_| invalid("integer text is not UTF-8"))?,
                        ));
                    }
                    if wire == DataType::Binary {
                        return Ok(PreparedWire::Binary(integer.to_be_bytes()));
                    }
                    ValueCodec::coerce_i64_to_value(integer, wire, &identity)
                        .ok_or_else(|| invalid("native quantity exceeds declared type"))?
                }
            }
            Value::Money(number) => {
                if wire != DataType::String || !point.transform.is_identity_numeric() {
                    return Err(invalid(
                        "financial decimals require String and an identity transform",
                    ));
                }
                write!(text, "{number}").map_err(|_| invalid("money text exceeds native bound"))?;
                return Ok(PreparedWire::Text(
                    <&str>::try_from(&*text).map_err(|_| invalid("money text is not UTF-8"))?,
                ));
            }
            Value::Status(status) if wire == DataType::String => {
                write!(text, "{}", status.0)
                    .map_err(|_| invalid("status text exceeds native bound"))?;
                return Ok(PreparedWire::Text(
                    <&str>::try_from(&*text).map_err(|_| invalid("status text is not UTF-8"))?,
                ));
            }
            Value::Status(status) if wire == DataType::Binary => {
                return Ok(PreparedWire::Binary(u64::from(status.0).to_be_bytes()))
            }
            Value::Status(status) => {
                ValueCodec::coerce_u64_to_value(u64::from(status.0), wire, &identity)
                    .ok_or_else(|| invalid("raw ST exceeds declared type"))?
            }
            Value::Octet(value) if wire == DataType::String => {
                write!(text, "{value}").map_err(|_| invalid("octet text exceeds native bound"))?;
                return Ok(PreparedWire::Text(
                    <&str>::try_from(&*text).map_err(|_| invalid("octet text is not UTF-8"))?,
                ));
            }
            Value::Octet(value) if wire == DataType::Binary => {
                return Ok(PreparedWire::Binary(u64::from(value).to_be_bytes()))
            }
            Value::Octet(value) => {
                ValueCodec::coerce_u64_to_value(u64::from(value), wire, &identity)
                    .ok_or_else(|| invalid("native octet exceeds declared type"))?
            }
            Value::Calendar(calendar) => {
                if wire != DataType::Timestamp {
                    return Err(invalid(
                        "native calendar requires Timestamp type and explicit timezone",
                    ));
                }
                NGValue::Timestamp(
                    crate::time::project(calendar, utc_offset_minutes)?.timestamp_millis(),
                )
            }
        };
        Ok(PreparedWire::Scalar(scalar))
    }
}

fn invalid(reason: &str) -> DriverError {
    DriverError::ValidationError(format!("CJ/T188 native projection: {reason}"))
}

/// Qualify configured projection before acquiring the bus or sending an original request.
pub fn validate(
    point: &Cjt188Point,
    field: Field,
    utc_offset_minutes: Option<i16>,
) -> DriverResult<()> {
    let wire = point.wire_data_type();
    if matches!(field.format, Format::Money { .. })
        && (wire != DataType::String
            || point.logical_data_type() != DataType::String
            || !point.transform.is_identity_numeric())
    {
        return Err(invalid(
            "financial decimals require exact String without numeric transforms",
        ));
    }
    if let Format::Money { bytes, .. } = field.format {
        if let Some(unit) = point.unit.as_deref() {
            let valid = if bytes == 3 {
                matches!(unit, "CNY/m3" | "CNY/m³" | "元/m³" | "元/单位用量")
            } else {
                matches!(unit, "CNY" | "元")
            };
            if !valid {
                return Err(invalid("financial unit conflicts with the original CNY amount or CNY-per-consumption price"));
            }
        }
    }
    if field.format == Format::Calendar
        && (wire != DataType::Timestamp || utc_offset_minutes.is_none())
    {
        return Err(invalid(
            "calendar projection requires Timestamp and sourceUtcOffsetMinutes",
        ));
    }
    if let Format::Decimal {
        dimension: Some(dimension),
        ..
    } = field.format
    {
        if let Some(unit) = point.unit.as_deref() {
            let unit = unit
                .parse::<ng_proto_cjt188::value::Unit>()
                .map_err(|error| invalid(&error.to_string()))?;
            if unit.dimension() != dimension {
                return Err(invalid(
                    "engineering output unit has another physical dimension",
                ));
            }
        }
    }
    fixed_factor(field, point.unit.as_deref())?;
    Ok(())
}

fn fixed_factor(field: Field, target: Option<&str>) -> DriverResult<(u64, u64)> {
    let Some(target) = target else {
        return Ok((1, 1));
    };
    match (field.fixed_unit(), target) {
        (Some(FixedUnit::Celsius), "℃" | "°C" | "degC")
        | (Some(FixedUnit::Kilopascal), "kPa")
        | (Some(FixedUnit::Hour), "h")
        | (Some(FixedUnit::CubicMetre), "m3" | "m³") => Ok((1, 1)),
        (Some(FixedUnit::Kilopascal), "Pa") | (Some(FixedUnit::CubicMetre), "L") => Ok((1000, 1)),
        (Some(FixedUnit::Kilopascal), "MPa") => Ok((1, 1000)),
        (Some(FixedUnit::Hour), "s") => Ok((3600, 1)),
        (None, _) => Ok((1, 1)),
        _ => Err(invalid(
            "engineering output unit conflicts with the original fixed field unit",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use chrono::TimeZone;
    use ng_gateway_sdk::southward::types::{AccessMode, DataPointType};
    use ng_proto_cjt188::{
        identity::{Di, MeterType, Profile},
        record::Schema,
    };
    use std::error::Error;

    fn point(field: &str, data_type: DataType) -> Cjt188Point {
        Cjt188Point {
            id: 1,
            device_id: 1,
            name: field.into(),
            key: field.into(),
            r#type: DataPointType::Telemetry,
            data_type,
            access_mode: AccessMode::Read,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            di: 0x901f,
            field_key: field.into(),
        }
    }
    #[test]
    fn water_calendar_status_projection_requires_explicit_timezone_and_retains_original_receive_time(
    ) -> Result<(), Box<dyn Error>> {
        let raw = Bytes::from_static(&[
            0, 0x34, 0x12, 0, 0x2c, 0, 0, 0x10, 0, 0x2c, 0, 0x30, 0x14, 8, 1, 0x26, 0x20, 0x34,
            0x12,
        ]);
        let record = Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0x901f))?
            .decode(raw)?;
        let received = chrono::Utc::now();
        let flow = PreparedSample::new(
            &point("current_flow", DataType::Float64),
            record.field("current_flow").ok_or("no flow")?,
            received,
            None,
            &mut BoundedText::default(),
        )
        .and_then(|projection| projection.materialize(Arc::from("current_flow")))?;
        assert_eq!(flow.value, Some(NGValue::Float64(1234.0)));
        assert_eq!(flow.received_time, Some(received));
        assert_eq!(flow.source_time, None);
        let time = record.field("datetime").ok_or("no time")?;
        assert!(PreparedSample::new(
            &point("datetime", DataType::Timestamp),
            time,
            received,
            None,
            &mut BoundedText::default()
        )
        .and_then(|projection| projection.materialize(Arc::from("datetime")))
        .is_err());
        let projected = PreparedSample::new(
            &point("datetime", DataType::Timestamp),
            time,
            received,
            Some(480),
            &mut BoundedText::default(),
        )
        .and_then(|projection| projection.materialize(Arc::from("datetime")))?;
        let expected = chrono::Utc
            .with_ymd_and_hms(2026, 1, 8, 6, 30, 0)
            .single()
            .ok_or("invalid expected UTC")?;
        assert_eq!(
            projected.value,
            Some(NGValue::Timestamp(expected.timestamp_millis()))
        );
        assert_eq!(
            PreparedSample::new(
                &point("status", DataType::UInt16),
                record.field("status").ok_or("no ST")?,
                received,
                None,
                &mut BoundedText::default()
            )
            .and_then(|projection| projection.materialize(Arc::from("status")))?
            .value,
            Some(NGValue::UInt16(0x1234))
        );
        Ok(())
    }
    #[test]
    fn units_transform_integer_precision_and_native_availability_are_distinct(
    ) -> Result<(), Box<dyn Error>> {
        let raw = Bytes::from_static(&[
            0x34, 0x12, 0, 0, 0x2c, 0xee, 0xee, 0xee, 0xee, 0xee, 0, 0, 0, 1, 1, 0x26, 0x20, 0, 0,
        ]);
        let record = Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0x901f))?
            .decode(raw)?;
        let mut flow = point("current_flow", DataType::Float64);
        flow.unit = Some("L".into());
        flow.transform.transform_scale = Some(2.0);
        let source = record.field("current_flow").ok_or("no flow")?;
        assert_eq!(
            PreparedSample::new(
                &flow,
                source,
                chrono::Utc::now(),
                None,
                &mut BoundedText::default()
            )
            .and_then(|projection| projection.materialize(Arc::from(flow.key.as_str())))?
            .value,
            Some(NGValue::Float64(24680.0))
        );
        flow.data_type = DataType::Int64;
        flow.unit = Some("m3".into());
        assert!(
            PreparedSample::new(
                &flow,
                source,
                chrono::Utc::now(),
                None,
                &mut BoundedText::default()
            )
            .and_then(|projection| projection.materialize(Arc::from(flow.key.as_str())))
            .is_err(),
            "fractional wire values must not round into integers"
        );
        let unavailable = PreparedSample::new(
            &point("settlement_flow", DataType::Float64),
            record.field("settlement_flow").ok_or("no settlement")?,
            chrono::Utc::now(),
            None,
            &mut BoundedText::default(),
        )
        .and_then(|projection| projection.materialize(Arc::from("settlement_flow")))?;
        assert_eq!(unavailable.value, None);
        assert_eq!(
            unavailable.source_quality.validity,
            QualityValidity::Invalid
        );
        assert_eq!(
            unavailable
                .source_quality
                .raw
                .ok_or("no raw")?
                .bytes
                .as_ref(),
            &[0xee; 5]
        );
        Ok(())
    }
    #[test]
    fn money_projection_preserves_exact_decimal_text_and_refuses_float_and_transform_contracts(
    ) -> Result<(), Box<dyn Error>> {
        let record = Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0x8102))?
            .decode(Bytes::from_static(&[
                0x34, 0x12, 0, 0, 0, 0, 0x56, 0x34, 0x12, 0, 0, 0, 0x99, 0x99, 0x99,
            ]))?;
        let field = record.field("price_1").ok_or("no price")?;
        let money = point("price_1", DataType::String);
        assert_eq!(
            PreparedSample::new(
                &money,
                field,
                chrono::Utc::now(),
                None,
                &mut BoundedText::default()
            )
            .and_then(|projection| projection.materialize(Arc::from(money.key.as_str())))?
            .value,
            Some(NGValue::String(Arc::from("12.34")))
        );
        assert!(validate(&point("price_1", DataType::Float64), field.field, None).is_err());
        let mut mislabeled = money.clone();
        mislabeled.unit = Some("USD".into());
        assert!(validate(&mislabeled, field.field, None).is_err());
        mislabeled.unit = Some("CNY/m3".into());
        validate(&mislabeled, field.field, None)?;
        let mut transformed = money;
        transformed.transform.transform_scale = Some(2.0);
        assert!(validate(&transformed, field.field, None).is_err());
        Ok(())
    }
}
