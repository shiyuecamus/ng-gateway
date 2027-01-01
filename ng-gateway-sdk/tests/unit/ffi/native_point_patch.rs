//! Partial evidence preserves both unchanged fields and explicit source decisions.

use super::{NgPointPatch, NG_STATUS_INVALID_BUFFER};
use crate::{
    admission::{ByteBudget, ByteLease},
    ffi::abi,
    ingress::{PointPatch, SourceTimeUpdate, SourceTimestamp},
};

use chrono::{DateTime, Utc};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    sample::{
        time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
        QualityValidity, SampleOrigin, SourceQuality, TimeQuality,
    },
    value::NGValue,
};
use std::{error::Error as StdError, sync::Arc};

#[test]
fn native_point_patch_keeps_unchanged_reported_and_unavailable_evidence(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(32 * 1024)?;
    let before = original.used_bytes();
    let time = DateTime::<Utc>::from_timestamp(100, 123_456_789).ok_or("fixture time")?;
    let mut patch = PointPatch {
        device_id: 71,
        point_id: 72,
        point_key: Arc::from("继保"),
        value: None,
        source_quality: None,
        source_time: None,
        protocol_time: None,
        received_time: time,
        origin: SampleOrigin {
            source_id: Some(Arc::from("report")),
            config_epoch: ConfigEpoch::from_raw(u64::MAX),
            session_epoch: SessionEpoch::from_raw(1),
            source_epoch: None,
        },
    };
    let raw = NgPointPatch::borrow(&patch);
    let mut credit = ByteLease::new(original.clone());
    // SAFETY: All borrowed patch fields remain live for this synchronous copy.
    let unchanged = unsafe { raw.receive_into(&mut credit) }
        .map_err(|status| format!("patch receive status {status}"))?;
    assert!(unchanged.source_time.is_none() && unchanged.source_quality.is_none());
    assert!(unchanged.value.is_none() && unchanged.protocol_time.is_none());
    assert_eq!(unchanged.origin, patch.origin);
    assert_eq!(unchanged.point_key, patch.point_key);
    assert_eq!(unchanged.received_time, time);
    drop(unchanged);
    drop(credit);
    assert_eq!(original.used_bytes(), before);

    patch.value = Some(NGValue::UInt64(u64::MAX));
    patch.source_quality = Some(SourceQuality {
        validity: QualityValidity::Unknown,
        raw: None,
        test: Some(false),
    });
    patch.source_time = Some(SourceTimeUpdate::Unavailable(SourceTimeStatus::NotBound));
    patch.protocol_time = Some(ProtocolTimestamp {
        kind: ProtocolTimeKind::ReportCreated,
        time,
    });
    let raw = NgPointPatch::borrow(&patch);
    let mut credit = ByteLease::new(original.clone());
    // SAFETY: The original typed source retains all borrowed fields during receipt.
    let missing = unsafe { raw.receive_into(&mut credit) }
        .map_err(|status| format!("patch receive status {status}"))?;
    assert_eq!(missing.value, patch.value);
    assert_eq!(missing.source_quality, patch.source_quality);
    assert_eq!(missing.protocol_time, patch.protocol_time);
    assert!(matches!(
        missing.source_time,
        Some(SourceTimeUpdate::Unavailable(SourceTimeStatus::NotBound))
    ));
    drop(missing);
    drop(credit);
    assert_eq!(original.used_bytes(), before);

    let quality = TimeQuality {
        validity: QualityValidity::Good,
        clock_failure: Some(false),
        clock_not_synchronized: None,
        leap_seconds_known: Some(true),
        summer_time: None,
        substituted: None,
        accuracy: Some(0),
        raw: None,
    };
    patch.source_time = Some(SourceTimeUpdate::Provided(SourceTimestamp {
        time,
        quality: Some(quality.clone()),
    }));
    let raw = NgPointPatch::borrow(&patch);
    let mut credit = ByteLease::new(original.clone());
    // SAFETY: The original patch and its quality evidence remain live during receipt.
    let reported = unsafe { raw.receive_into(&mut credit) }
        .map_err(|status| format!("patch receive status {status}"))?;
    assert!(
        matches!(&reported.source_time, Some(SourceTimeUpdate::Provided(source))
        if source.time == time && source.quality.as_ref() == Some(&quality))
    );
    drop(reported);
    drop(credit);
    assert_eq!(original.used_bytes(), before);
    Ok(())
}

#[test]
fn native_point_patch_refuses_inconsistent_presence_without_charge() -> Result<(), Box<dyn StdError>>
{
    let original = ByteBudget::try_new(8192)?;
    let before = original.used_bytes();
    let source = PointPatch {
        device_id: 1,
        point_id: 2,
        point_key: Arc::from("point"),
        value: None,
        source_quality: None,
        source_time: None,
        protocol_time: None,
        received_time: DateTime::<Utc>::UNIX_EPOCH,
        origin: SampleOrigin::default(),
    };
    // A present zero host session and a source time without its matching
    // presence flag must each fail on a fresh input with independent credit.
    for (flags, present) in [(abi::NG_SAMPLE_ORIGIN_SESSION, 0), (0, 1)] {
        let mut raw = NgPointPatch::borrow(&source);
        let mut credit = ByteLease::new(original.clone());
        raw.origin.flags = flags;
        raw.source_time.present = present;
        assert!(matches!(
            // SAFETY: Only fixed presence bits differ. The source owns all borrowed buffers.
            unsafe { raw.receive_into(&mut credit) },
            Err(NG_STATUS_INVALID_BUFFER)
        ));
        assert_eq!(credit.bytes(), 0);
        drop(credit);
        assert_eq!(original.used_bytes(), before);
    }
    Ok(())
}
