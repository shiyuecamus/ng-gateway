//! Gateway samples become native values only after original-domain admission.

use chrono::{TimeZone, Utc};
use ng_gateway_models::sample::{Freshness, QualityValidity};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::delivery_view::{BorrowedPointSample, BorrowedValue};
use opcua_types::{
    admission::{buffer::ByteBuffer, DecodeScope, Decoded},
    ByteString, DataValue, DateTime, EncodingResult, Error, StatusCode, UAString, Variant,
};
use std::io::Write;

/// Admit every real string, binary and boxed timestamp before converting the borrowed value.
pub fn value_to_variant(
    value: BorrowedValue<'_>,
    scope: DecodeScope,
) -> EncodingResult<Decoded<Variant>> {
    let scalar = match value {
        BorrowedValue::Boolean(value) => Variant::Boolean(value),
        BorrowedValue::Int8(value) => Variant::SByte(value),
        BorrowedValue::UInt8(value) => Variant::Byte(value),
        BorrowedValue::Int16(value) => Variant::Int16(value),
        BorrowedValue::UInt16(value) => Variant::UInt16(value),
        BorrowedValue::Int32(value) => Variant::Int32(value),
        BorrowedValue::UInt32(value) => Variant::UInt32(value),
        BorrowedValue::Int64(value) => Variant::Int64(value),
        BorrowedValue::UInt64(value) => Variant::UInt64(value),
        BorrowedValue::Float32(value) => Variant::Float(value),
        BorrowedValue::Float64(value) => Variant::Double(value),
        BorrowedValue::Int128(value) => {
            // A signed 128-bit decimal needs at most 40 UTF-8 bytes.
            let mut output = ByteBuffer::new(&scope, 40)?;
            if write!(&mut output, "{value}").is_err() {
                return Err(Error::new(
                    output.failure().unwrap_or(StatusCode::BadEncodingError),
                    "Cannot construct admitted Int128 text",
                ));
            }
            return output
                .finish()?
                .try_map(|bytes| {
                    String::from_utf8(bytes)
                        .map(|text| Variant::String(UAString::from(text)))
                        .map_err(|_| StatusCode::BadEncodingError)
                })
                .map_err(|status| Error::new(status, "Int128 output is not UTF-8"));
        }
        BorrowedValue::String(value) => {
            return Ok(Decoded::<UAString>::try_from((value, scope))?.map(Variant::String))
        }
        BorrowedValue::Binary(value) => {
            let mut bytes = scope.vector::<u8>(value.len())?;
            bytes.extend_from_slice(value);
            Variant::ByteString(ByteString::from(bytes))
        }
        BorrowedValue::Timestamp(milliseconds) => {
            let time = Utc
                .timestamp_millis_opt(milliseconds)
                .single()
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadOutOfRange,
                        "Gateway timestamp is outside the UTC domain",
                    )
                })?;
            if time < DateTime::epoch().as_chrono() || time > DateTime::endtimes().as_chrono() {
                return Err(Error::new(
                    StatusCode::BadOutOfRange,
                    "Gateway timestamp is outside the OPC UA domain",
                ));
            }
            scope.reserve_array::<DateTime>(1)?;
            Variant::DateTime(Box::new(DateTime::from(time)))
        }
    };
    Ok(scope.finish(scalar))
}

/// Preserve source, receipt and state provenance; resource refusal stays a typed operation error.
pub fn sample_to_data_value(
    sample: &BorrowedPointSample<'_>,
    budget: &ByteBudget,
) -> EncodingResult<Decoded<DataValue>> {
    let quality = match sample.freshness {
        Freshness::Unknown | Freshness::Recovering => StatusCode::BadWaitingForInitialData,
        Freshness::Stale => StatusCode::BadNoCommunication,
        Freshness::Current => match sample.source_quality.validity {
            QualityValidity::Good => StatusCode::Good,
            QualityValidity::Invalid => StatusCode::Bad,
            QualityValidity::Unknown | QualityValidity::Questionable => StatusCode::Uncertain,
        },
    };
    let value = match sample.value {
        Some(value) => value_to_variant(value, DecodeScope::new(budget)),
        None => Ok(DecodeScope::new(budget).finish(Variant::Empty)),
    };
    let owner = match value {
        Ok(value) => value.map(|value| (value, quality)),
        Err(error)
            if matches!(
                error.status(),
                StatusCode::BadEncodingLimitsExceeded
                    | StatusCode::BadOutOfMemory
                    | StatusCode::BadInternalError
            ) =>
        {
            return Err(error)
        }
        Err(error) => DecodeScope::new(budget).finish((Variant::Empty, error.status())),
    };
    Ok(owner.map(|(value, status)| DataValue {
        value: Some(value),
        source_timestamp: sample.source_time.map(DateTime::from),
        server_timestamp: sample.gateway_time().map(DateTime::from),
        status: Some(status),
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::sample_to_data_value;
    use chrono::{Duration, Utc};
    use ng_gateway_models::{
        sample::{Freshness, PointSample, QualityValidity},
        value::NGValue,
    };
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::delivery_view::BorrowedPointSample;
    use opcua_types::{DateTime, StatusCode, Variant};
    use std::sync::Arc;

    /// An out-of-range timestamp value must fail encoding instead of becoming the current clock.
    #[test]
    fn invalid_timestamp_values_fail_closed_without_fabricating_now() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let sample = PointSample::observed(
            1,
            Arc::from("time"),
            NGValue::Timestamp(i64::MAX),
            Utc::now(),
        );
        let output = sample_to_data_value(&BorrowedPointSample::from_sample(&sample), &budget)
            .expect("admitted sample fixture");
        assert_eq!(output.status, Some(StatusCode::BadOutOfRange));
        assert_eq!(output.value, Some(Variant::Empty));
        assert_eq!(output.source_timestamp, None);
    }

    /// Re-observation refreshes the server clock while leaving source and state clocks intact.
    #[test]
    fn unchanged_observation_uses_reception_time_for_server_timestamp() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let now = Utc::now();
        let mut sample =
            PointSample::observed(1, Arc::from("position"), NGValue::Boolean(true), now);
        let received = now + Duration::seconds(10);
        sample.received_time = Some(received);
        let output = sample_to_data_value(&BorrowedPointSample::from_sample(&sample), &budget)
            .expect("admitted sample fixture");
        assert_eq!(output.server_timestamp, Some(DateTime::from(received)));
        assert_eq!(output.source_timestamp, None);
    }

    #[test]
    fn quality_and_staleness_reach_the_address_space_value() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let now = Utc::now();
        let mut sample =
            PointSample::observed(1, Arc::from("position"), NGValue::Boolean(true), now);
        sample.source_quality.validity = QualityValidity::Good;
        assert_eq!(
            sample_to_data_value(&BorrowedPointSample::from_sample(&sample), &budget)
                .expect("admitted sample fixture")
                .status,
            Some(StatusCode::Good)
        );
        sample.source_quality.validity = QualityValidity::Invalid;
        assert_eq!(
            sample_to_data_value(&BorrowedPointSample::from_sample(&sample), &budget)
                .expect("admitted sample fixture")
                .status,
            Some(StatusCode::Bad)
        );
        let stale = sample.with_freshness(Freshness::Stale, now);
        let output = sample_to_data_value(&BorrowedPointSample::from_sample(&stale), &budget)
            .expect("admitted stale sample fixture");
        assert_eq!(output.status, Some(StatusCode::BadNoCommunication));
        assert_eq!(output.source_timestamp, None);
        assert_eq!(
            output.value,
            sample_to_data_value(&BorrowedPointSample::from_sample(&sample), &budget)
                .expect("admitted sample fixture")
                .value
        );
    }
    #[test]
    fn native_sample_quota_refusal_is_not_relabelled_as_bad_sensor_quality() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let sample = PointSample::observed(
            1,
            Arc::from("text"),
            NGValue::String(Arc::from("温度")),
            Utc::now(),
        );
        assert!(
            matches!(sample_to_data_value(&BorrowedPointSample::from_sample(&sample), &budget), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
}
