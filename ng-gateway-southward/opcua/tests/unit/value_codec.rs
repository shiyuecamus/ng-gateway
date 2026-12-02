//! Exact scalar, source-quality and freshness regressions.

use super::{NativeValue, OpcUaCodec, ScalarProjection};
use chrono::Utc;
use ng_gateway_models::{
    sample::{Freshness, QualityValidity, SampleUpdateKind},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    transform::Transform,
};
use opcua_types::{DataValue, DateTime, StatusCode, UAString, Variant};
use std::sync::Arc;

/// The UA null-date sentinel means absent time even when an encoding mask includes it.
#[test]
fn null_source_and_server_timestamps_remain_unavailable() {
    let data = DataValue {
        source_timestamp: Some(DateTime::null()),
        server_timestamp: Some(DateTime::null()),
        ..Default::default()
    };
    let received = Utc::now();
    let sample = OpcUaCodec::point_sample(
        1,
        Arc::from("value"),
        Ok(Some(NGValue::Boolean(true))),
        &data,
        received,
    );
    assert_eq!(sample.source_time, None);
    assert_eq!(sample.protocol_time, None);
    assert_eq!(sample.received_time, Some(received));
}

#[test]
fn invalid_observation_preserves_missing_source_time() {
    let protocol_time = DateTime::from(Utc::now());
    let data = DataValue {
        status: Some(StatusCode::BadNoCommunication),
        server_timestamp: Some(protocol_time),
        ..Default::default()
    };
    let sample = OpcUaCodec::point_sample(1, Arc::from("temperature"), Ok(None), &data, Utc::now());
    assert_eq!(sample.source_time, None);
    assert_eq!(
        sample.protocol_time.map(|time| time.time),
        Some(protocol_time.as_chrono())
    );
    assert_eq!(sample.source_quality.validity, QualityValidity::Invalid);
    assert_eq!(sample.value, None);
}

#[test]
fn omitted_status_is_the_defined_good_code_without_inventing_source_time() {
    let data = DataValue {
        value: Some(Variant::Int32(7)),
        status: None,
        ..Default::default()
    };
    let sample = OpcUaCodec::point_sample(
        1,
        Arc::from("value"),
        Ok(Some(NGValue::Int32(7))),
        &data,
        Utc::now(),
    );
    assert_eq!(sample.source_quality.validity, QualityValidity::Good);
    assert_eq!(
        sample
            .source_quality
            .raw
            .as_ref()
            .map(|raw| raw.bytes.as_ref()),
        Some([0, 0, 0, 0].as_slice())
    );
    assert_eq!(sample.source_time, None);
}

#[test]
fn integer_wire_values_preserve_all_bits_before_logical_projection() -> DriverResult<()> {
    for (wire, kind, expected) in [
        (
            Variant::Int64(9_007_199_254_740_993),
            DataType::Int64,
            NGValue::Int64(9_007_199_254_740_993),
        ),
        (
            Variant::Int64(i64::MAX),
            DataType::Int64,
            NGValue::Int64(i64::MAX),
        ),
        (
            Variant::Int64(i64::MIN),
            DataType::Int64,
            NGValue::Int64(i64::MIN),
        ),
        (
            Variant::UInt64(u64::MAX),
            DataType::UInt64,
            NGValue::UInt64(u64::MAX),
        ),
    ] {
        assert_eq!(
            NGValue::try_from(ScalarProjection {
                value: &NGValue::from(
                    NativeValue::try_from(&wire)?.prepare(std::iter::once(kind))?
                ),
                wire: kind,
                logical: kind,
                transform: &Transform::default(),
            })?,
            expected
        );
    }
    Ok(())
}

#[test]
fn int128_uses_string_without_a_floating_conversion() -> DriverResult<()> {
    let input = Variant::String(UAString::from(i128::MAX.to_string()));
    assert_eq!(
        NGValue::try_from(ScalarProjection {
            value: &NGValue::from(
                NativeValue::try_from(&input)?.prepare(std::iter::once(DataType::Int128))?
            ),
            wire: DataType::Int128,
            logical: DataType::Int128,
            transform: &Transform::default(),
        })?,
        NGValue::Int128(i128::MAX)
    );
    assert!(matches!(
        NativeValue::try_from(&Variant::Double(1.0))?.prepare(std::iter::once(DataType::Int128)),
        Err(DriverError::ValidationError(_))
    ));
    Ok(())
}

#[test]
fn wrong_wire_type_is_stale_instead_of_a_fabricated_observation() -> DriverResult<()> {
    let value = Variant::Double(1.0);
    let failure = NativeValue::try_from(&value)?
        .prepare(std::iter::once(DataType::Int32))
        .map(NGValue::from);
    assert!(matches!(failure, Err(DriverError::ValidationError(_))));
    let sample = OpcUaCodec::point_sample(
        1,
        Arc::from("value"),
        failure.map(Some),
        &DataValue::default(),
        Utc::now(),
    );
    assert_eq!(sample.freshness, Freshness::Stale);
    assert_eq!(sample.update_kind, SampleUpdateKind::Freshness);
    assert_eq!(sample.value, None);
    assert_eq!(sample.source_quality.validity, QualityValidity::Unknown);
    assert_eq!(sample.received_time, None);
    Ok(())
}

#[test]
fn text_aliases_share_one_owner_after_wire_validation() -> DriverResult<()> {
    let input = Variant::String("value".into());
    assert!(matches!(
        NativeValue::try_from(&input)?.prepare(std::iter::once(DataType::Int64)),
        Err(DriverError::ValidationError(_))
    ));
    let material = NGValue::from(
        NativeValue::try_from(&input)?.prepare([DataType::Int64, DataType::String].into_iter())?,
    );
    let first = NGValue::try_from(ScalarProjection {
        value: &material,
        wire: DataType::String,
        logical: DataType::String,
        transform: &Transform::default(),
    })?;
    let second = NGValue::try_from(ScalarProjection {
        value: &material,
        wire: DataType::String,
        logical: DataType::String,
        transform: &Transform::default(),
    })?;
    let (NGValue::String(first), NGValue::String(second)) = (first, second) else {
        return Err(DriverError::ValidationError(
            "text projection changed wire type".into(),
        ));
    };
    assert!(Arc::ptr_eq(&first, &second));
    Ok(())
}

/// Bad source status forbids consuming even a present native value.
#[test]
fn bad_status_does_not_publish_an_unusable_value() {
    let data = DataValue {
        status: Some(StatusCode::BadNoCommunication),
        value: Some(Variant::Int32(123)),
        ..Default::default()
    };
    let sample = OpcUaCodec::point_sample(
        1,
        Arc::from("value"),
        Ok(Some(NGValue::Int32(123))),
        &data,
        Utc::now(),
    );
    assert_eq!(sample.source_quality.validity, QualityValidity::Invalid);
    assert_eq!(sample.value, None);
    assert_eq!(sample.update_kind, SampleUpdateKind::Observation);
}

/// Mixed aliases must retain String backing while the explicit Int128 profile
/// parses an exact decimal view from that same admitted material.
#[test]
fn mixed_string_and_int128_aliases_select_the_real_wire_before_allocation() -> DriverResult<()> {
    let decimal = i128::MIN.to_string();
    let input = Variant::String(decimal.as_str().into());
    for wires in [
        [DataType::Int128, DataType::String],
        [DataType::String, DataType::Int128],
    ] {
        let material = NGValue::from(NativeValue::try_from(&input)?.prepare(wires.into_iter())?);
        assert!(matches!(&material, NGValue::String(value) if value.as_ref() == decimal));
        assert_eq!(
            NGValue::try_from(ScalarProjection {
                value: &material,
                wire: DataType::Int128,
                logical: DataType::Int128,
                transform: &Transform::default(),
            })?,
            NGValue::Int128(i128::MIN)
        );
        assert!(matches!(
            NGValue::try_from(ScalarProjection {
                value: &material,
                wire: DataType::Int64,
                logical: DataType::Int64,
                transform: &Transform::default(),
            }),
            Err(DriverError::ValidationError(_))
        ));
    }
    Ok(())
}
