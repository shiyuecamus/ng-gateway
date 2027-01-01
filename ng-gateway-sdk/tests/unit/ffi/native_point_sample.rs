//! Source and gateway time, quality, and native ownership survive synchronous C transfer.

use super::{NgPointSample, NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT};
use crate::admission::ByteBudget;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    generation::ConfigEpoch,
    sample::{
        time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
        PointSample, QualityValidity, RawQuality, SampleOrigin, SourceQuality, TimeQuality,
    },
    value::NGValue,
};
use std::{error::Error as StdError, ptr, sync::Arc};

#[test]
fn native_point_sample_preserves_all_clock_and_quality_evidence() -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(64 * 1024)?;
    let base = original.used_bytes();
    let received_at = DateTime::from_timestamp(1_700_000_001, 654_321_987).ok_or("fixture time")?;
    let source_at = DateTime::from_timestamp(1_700_000_000, 123_000_456).ok_or("fixture time")?;
    let mut sample = PointSample::observed(
        71,
        Arc::from("组合点位"),
        NGValue::Float64(f64::from_bits(0x7ff8_0000_0043_2100)),
        received_at,
    );
    sample.source_quality = SourceQuality {
        validity: QualityValidity::Questionable,
        raw: Some(RawQuality {
            protocol: Arc::from("iec61850.quality"),
            bytes: Arc::from([0xa2, 0x08]),
            bit_len: 13,
        }),
        test: Some(false),
    };
    sample.source_time_status = SourceTimeStatus::Provided;
    sample.source_time = Some(source_at);
    sample.time_quality = Some(TimeQuality {
        validity: QualityValidity::Good,
        clock_failure: Some(false),
        clock_not_synchronized: None,
        leap_seconds_known: Some(true),
        summer_time: None,
        substituted: Some(true),
        accuracy: Some(0),
        raw: Some(RawQuality {
            protocol: Arc::from("iec61850.timeQuality"),
            bytes: Arc::from([0x83]),
            bit_len: 8,
        }),
    });
    sample.protocol_time = Some(ProtocolTimestamp {
        kind: ProtocolTimeKind::DatasetStateChanged,
        time: source_at,
    });
    sample.origin = SampleOrigin {
        source_id: Some(Arc::from("原源")),
        config_epoch: ConfigEpoch::from_raw(u64::MAX),
        session_epoch: None,
        source_epoch: Some(0),
    };
    let raw =
        NgPointSample::borrow(&sample).map_err(|status| format!("sample wire status {status}"))?;
    // SAFETY: The sample and every borrowed field stay live through this synchronous copy.
    let received = unsafe { raw.receive(&original) }
        .map_err(|status| format!("sample receive status {status}"))?;
    assert!(sample.has_same_state(&received));
    assert_eq!(received.received_time, sample.received_time);
    assert_eq!(received.state_changed_at, sample.state_changed_at);
    assert_eq!(received.protocol_time, sample.protocol_time);
    assert_eq!(received.source_quality, sample.source_quality);
    assert_eq!(received.time_quality, sample.time_quality);
    assert_eq!(received.origin, sample.origin);
    assert_eq!(received.data_time(), sample.data_time());
    assert_eq!(
        original.used_bytes() - base,
        sample
            .retained_heap_bytes()
            .ok_or("unrepresentable sample storage")?
    );
    drop(received);
    assert_eq!(original.used_bytes(), base);
    let mut missing = PointSample::uninitialized(72, Arc::from(""), DateTime::<Utc>::UNIX_EPOCH);
    missing.origin.source_id = Some(Arc::from(""));
    let raw =
        NgPointSample::borrow(&missing).map_err(|status| format!("sample wire status {status}"))?;
    // SAFETY: The empty-but-present text and absent clocks belong to the same original sample.
    let received = unsafe { raw.receive(&original) }
        .map_err(|status| format!("sample receive status {status}"))?;
    assert_eq!(&*received, &missing);
    drop(received);
    assert_eq!(original.used_bytes(), base);
    Ok(())
}

#[test]
fn native_point_sample_refusal_drops_partial_copies_before_returning(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(8192)?;
    let mut existing = original
        .reserve(17)
        .ok_or("missing existing batch reservation")?;
    let used = original.used_bytes();
    let mut sample = PointSample::observed(
        73,
        Arc::from("bounded"),
        NGValue::Int32(11),
        DateTime::<Utc>::UNIX_EPOCH,
    );
    sample.origin.source_id = Some(Arc::from("source".repeat(50)));
    let mut bad =
        NgPointSample::borrow(&sample).map_err(|status| format!("sample wire status {status}"))?;
    bad.state_changed_at.present = 0;
    // SAFETY: The original sample still owns all bytes; only the fixed presence tag was altered.
    assert!(matches!(
        // SAFETY: The malformed descriptor retains live borrowed storage throughout validation.
        unsafe { bad.receive_into(&mut existing) },
        Err(NG_STATUS_INVALID_BUFFER)
    ));
    assert_eq!(existing.bytes(), 17);
    assert_eq!(original.used_bytes(), used);
    let raw =
        NgPointSample::borrow(&sample).map_err(|status| format!("sample wire status {status}"))?;
    let pressure = original
        .reserve(original.limit() - original.used_bytes() - 128)
        .ok_or("missing pressure fixture")?;
    // SAFETY: The original source and its borrowed labels remain live through the refusal.
    assert!(matches!(
        // SAFETY: The sample buffers remain live while the receiver refuses the insufficient credit.
        unsafe { raw.receive_into(&mut existing) },
        Err(NG_STATUS_RESOURCE_LIMIT)
    ));
    assert_eq!(existing.bytes(), 17);
    assert_eq!(original.used_bytes(), original.limit() - 128);
    drop(pressure);
    // SAFETY: The same original sample keeps the borrowed fields live through retry.
    let accepted = unsafe { raw.receive_into(&mut existing) }
        .map_err(|status| format!("sample retry status {status}"))?;
    assert_eq!(accepted, sample);
    assert_eq!(
        existing.bytes(),
        17 + sample.retained_heap_bytes().ok_or("sample size")?
    );
    drop(accepted);
    drop(existing);
    assert_eq!(original.used_bytes(), used - 17);
    Ok(())
}

#[test]
fn registered_key_reuse_requires_identical_borrowed_bytes_and_preserves_errors(
) -> Result<(), Box<dyn StdError>> {
    let key: Arc<str> = Arc::from("测量温度/1");
    let foreign = PointSample::observed(
        2,
        Arc::from(key.as_ref()),
        NGValue::Int32(12),
        DateTime::<Utc>::UNIX_EPOCH,
    );
    let mut raw = NgPointSample::borrow(&foreign).map_err(|code| format!("wire status {code}"))?;
    assert!(!Arc::ptr_eq(&key, &foreign.point_key));
    // SAFETY: The foreign sample lends its original fields throughout each synchronous call.
    let sample = unsafe { raw.copy_with(4096, Some(&key), &mut |_| false) }
        .map_err(|code| format!("registered key status {code}"))?;
    assert!(Arc::ptr_eq(&sample.point_key, &key));
    assert_eq!(sample, foreign);
    let other: Arc<str> = Arc::from("测量温度/2");
    for registered in [Some(&other), None] {
        // SAFETY: The same foreign fields remain borrowed, including when credit is refused.
        assert!(matches!(
            // SAFETY: The test owns all sample and key storage while the admission callback refuses the copy.
            unsafe { raw.copy_with(4096, registered, &mut |_| false) },
            Err(NG_STATUS_RESOURCE_LIMIT)
        ));
        // SAFETY: The original sample still owns all its fields.
        let copied = unsafe { raw.copy_with(4096, registered, &mut |_| true) }
            .map_err(|code| format!("fallback status {code}"))?;
        assert_eq!(copied, foreign);
        assert!(!Arc::ptr_eq(&copied.point_key, &foreign.point_key));
        assert!(!Arc::ptr_eq(&copied.point_key, &other));
    }
    // SAFETY: The original live byte range exceeds the receiving limit.
    assert!(matches!(
        // SAFETY: The original key and sample remain borrowed until the length check returns.
        unsafe { raw.copy_with(1, Some(&key), &mut |_| true) },
        Err(NG_STATUS_RESOURCE_LIMIT)
    ));
    let invalid = [0xffu8];
    raw.point_key.data = invalid.as_ptr();
    raw.point_key.len = 1;
    // SAFETY: The invalid UTF-8 byte remains live for this call.
    assert!(matches!(
        // SAFETY: Both the incompatible key and the original buffers remain live throughout validation.
        unsafe { raw.copy_with(4096, Some(&key), &mut |_| true) },
        Err(NG_STATUS_INVALID_BUFFER)
    ));
    raw.point_key.data = ptr::null();
    // SAFETY: A missing pointer is rejected before attempting a borrow.
    assert!(matches!(
        // SAFETY: The fixture retains the backing during the invalid metadata check.
        unsafe { raw.copy_with(4096, Some(&key), &mut |_| true) },
        Err(NG_STATUS_INVALID_BUFFER)
    ));
    Ok(())
}
