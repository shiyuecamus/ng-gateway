use chrono::{TimeZone, Utc};
use ng_gateway_sdk::{
    sample::{Freshness, PointSample, QualityValidity},
    value::NGValue,
};
use opcua::types::{ByteString, DataValue, DateTime, StatusCode, UAString, Variant};

/// Convert NGValue to OPC UA Variant.
///
/// Notes:
/// - Timestamp is treated as Unix time in milliseconds (SDK contract)
/// - String and Binary try to avoid extra copies where possible, but OPC UA types
///   may still require owned buffers.
pub fn value_to_variant(v: &NGValue) -> Result<Variant, StatusCode> {
    Ok(match v {
        NGValue::Boolean(x) => Variant::Boolean(*x),
        NGValue::Int8(x) => Variant::SByte(*x),
        NGValue::UInt8(x) => Variant::Byte(*x),
        NGValue::Int16(x) => Variant::Int16(*x),
        NGValue::UInt16(x) => Variant::UInt16(*x),
        NGValue::Int32(x) => Variant::Int32(*x),
        NGValue::UInt32(x) => Variant::UInt32(*x),
        NGValue::Int64(x) => Variant::Int64(*x),
        NGValue::Int128(x) => Variant::String(UAString::from(x.to_string())),
        NGValue::UInt64(x) => Variant::UInt64(*x),
        NGValue::Float32(x) => Variant::Float(*x),
        NGValue::Float64(x) => Variant::Double(*x),
        NGValue::String(s) => Variant::String(UAString::from(s.as_ref())),
        NGValue::Binary(b) => Variant::ByteString(ByteString::from(b.as_ref())),
        NGValue::Timestamp(ms) => {
            let dt = Utc
                .timestamp_millis_opt(*ms)
                .single()
                .ok_or(StatusCode::BadOutOfRange)?;
            if dt < DateTime::epoch().as_chrono() || dt > DateTime::endtimes().as_chrono() {
                return Err(StatusCode::BadOutOfRange);
            }
            Variant::DateTime(Box::new(DateTime::from(dt)))
        }
    })
}

/// Map source validity and gateway freshness without inventing a source timestamp.
pub fn sample_to_data_value(sample: &PointSample) -> DataValue {
    let status = match sample.freshness {
        Freshness::Unknown | Freshness::Recovering => StatusCode::BadWaitingForInitialData,
        Freshness::Stale => StatusCode::BadNoCommunication,
        Freshness::Current => match sample.source_quality.validity {
            QualityValidity::Good => StatusCode::Good,
            QualityValidity::Invalid => StatusCode::Bad,
            QualityValidity::Unknown | QualityValidity::Questionable => StatusCode::Uncertain,
        },
    };
    let (value, status) = match sample.value.as_ref().map(value_to_variant).transpose() {
        Ok(value) => (value.unwrap_or(Variant::Empty), status),
        Err(status) => (Variant::Empty, status),
    };
    DataValue {
        value: Some(value),
        source_timestamp: sample.source_time.map(DateTime::from),
        server_timestamp: sample.gateway_time().map(DateTime::from),
        status: Some(status),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::sample_to_data_value;
    use chrono::Utc;
    use ng_gateway_sdk::{
        sample::{Freshness, PointSample, QualityValidity},
        value::NGValue,
    };
    use opcua::types::StatusCode;
    use std::sync::Arc;

    /// An out-of-range timestamp value must fail encoding instead of becoming the current clock.
    #[test]
    fn invalid_timestamp_values_fail_closed_without_fabricating_now() {
        let sample = PointSample::observed(
            1,
            Arc::from("time"),
            NGValue::Timestamp(i64::MAX),
            Utc::now(),
        );
        let output = sample_to_data_value(&sample);
        assert_eq!(output.status, Some(StatusCode::BadOutOfRange));
        assert_eq!(output.value, Some(opcua::types::Variant::Empty));
        assert_eq!(output.source_timestamp, None);
    }

    /// Re-observation refreshes the server clock while leaving source and state clocks intact.
    #[test]
    fn unchanged_observation_uses_reception_time_for_server_timestamp() {
        let now = Utc::now();
        let mut sample =
            PointSample::observed(1, Arc::from("position"), NGValue::Boolean(true), now);
        let received = now + chrono::Duration::seconds(10);
        sample.received_time = Some(received);
        let output = sample_to_data_value(&sample);
        assert_eq!(
            output.server_timestamp,
            Some(opcua::types::DateTime::from(received))
        );
        assert_eq!(output.source_timestamp, None);
    }

    #[test]
    fn quality_and_staleness_reach_the_address_space_value() {
        let now = Utc::now();
        let mut sample =
            PointSample::observed(1, Arc::from("position"), NGValue::Boolean(true), now);
        sample.source_quality.validity = QualityValidity::Good;
        assert_eq!(sample_to_data_value(&sample).status, Some(StatusCode::Good));
        sample.source_quality.validity = QualityValidity::Invalid;
        assert_eq!(sample_to_data_value(&sample).status, Some(StatusCode::Bad));
        let stale = sample.with_freshness(Freshness::Stale, now);
        let output = sample_to_data_value(&stale);
        assert_eq!(output.status, Some(StatusCode::BadNoCommunication));
        assert_eq!(output.source_timestamp, None);
        assert_eq!(output.value, sample_to_data_value(&sample).value);
    }
}
