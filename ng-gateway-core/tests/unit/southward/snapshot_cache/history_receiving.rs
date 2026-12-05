//! Only selected sample ownership is exercised; no driver or protocol is started.
use super::*;
use ng_gateway_models::{
    sample::{QualityValidity, RawQuality, TimeQuality},
    value::{binary::BinaryValue, NGValue},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, Shared},
};
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind},
};

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn selected_history_sample_keeps_namespace_priority_without_copying_other_maps() -> TestResult {
    let now = Utc::now();
    let mut snapshot = DeviceDataSnapshot::new(7, "source device", now);
    for (index, entries) in [
        &mut snapshot.telemetry,
        &mut snapshot.client_attributes,
        &mut snapshot.shared_attributes,
        &mut snapshot.server_attributes,
    ]
    .into_iter()
    .enumerate()
    {
        entries.insert(
            1,
            PointSnapshotEntry::new(
                PointSample::observed(
                    1,
                    Arc::from("selected"),
                    NGValue::UInt32(u32::try_from(index)?),
                    now,
                ),
                0,
            ),
        );
        // An unrelated large retained sample must not be copied or charged to this read.
        entries.insert(
            2,
            PointSnapshotEntry::new(
                PointSample::observed(
                    2,
                    Arc::from("other"),
                    NGValue::String(Arc::from("x".repeat(64 * 1024))),
                    now,
                ),
                0,
            ),
        );
    }
    let original = ByteBudget::try_new(4096)?;
    for expected in 0..4 {
        let receiving = DataLease::from(ByteLease::new(original.clone()));
        let observed = snapshot
            .receive_point(1, &receiving)?
            .ok_or("selected sample absent")?;
        assert_eq!(observed.value, Some(NGValue::UInt32(expected)));
        assert_eq!(observed.point_key.as_ref(), "selected");
        assert!(receiving.bytes() < 4096);
        drop(observed);
        match expected {
            0 => {
                snapshot.telemetry.remove(&1);
            }
            1 => {
                snapshot.client_attributes.remove(&1);
            }
            2 => {
                snapshot.shared_attributes.remove(&1);
            }
            _ => {
                snapshot.server_attributes.remove(&1);
            }
        }
    }
    let receiving = DataLease::from(ByteLease::new(original.clone()));
    assert!(snapshot.receive_point(1, &receiving)?.is_none());
    assert_eq!(receiving.bytes(), 0);
    Ok(())
}

#[test]
fn every_variable_sample_backing_refuses_recovers_and_survives_source_retirement() -> TestResult {
    for field in 0..8 {
        let now = Utc::now();
        let text: Arc<str> = Arc::from("界".repeat(6000));
        let bytes: Arc<[u8]> = Arc::from(vec![0x55; 18_000]);
        let mut sample =
            PointSample::observed(1, Arc::from("selected"), NGValue::Boolean(true), now);
        let raw = |protocol, bytes| RawQuality {
            protocol,
            bytes,
            bit_len: 8,
        };
        match field {
            0 => sample.point_key = Arc::clone(&text),
            1 => sample.value = Some(NGValue::String(Arc::clone(&text))),
            2 => sample.value = Some(NGValue::Binary(BinaryValue::from(vec![0x55; 18_000]))),
            3 => sample.origin.source_id = Some(Arc::clone(&text)),
            4 => sample.source_quality.raw = Some(raw(Arc::clone(&text), Arc::from([0x80_u8]))),
            5 => sample.source_quality.raw = Some(raw(Arc::from("quality"), Arc::clone(&bytes))),
            6 | 7 => {
                sample.time_quality = Some(TimeQuality {
                    validity: QualityValidity::Unknown,
                    clock_failure: None,
                    clock_not_synchronized: None,
                    leap_seconds_known: None,
                    summer_time: None,
                    substituted: None,
                    accuracy: None,
                    raw: Some(if field == 6 {
                        raw(Arc::clone(&text), Arc::from([0x80_u8]))
                    } else {
                        raw(Arc::from("time quality"), Arc::clone(&bytes))
                    }),
                })
            }
            _ => return Err(IoError::other("invalid finite fixture field").into()),
        }
        sample.value_type = sample.value.as_ref().map(NGValue::data_type);
        let mut snapshot = DeviceDataSnapshot::new(7, "source device", now);
        snapshot
            .telemetry
            .insert(1, PointSnapshotEntry::new(sample, 0));
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let available = original
            .limit()
            .checked_sub(original.used_bytes())
            .and_then(|value| value.checked_sub(4096))
            .ok_or_else(|| IoError::from(StdErrorKind::InvalidInput))?;
        let pressure = Buffer::try_new(&original, available, |_| 0_u8)?;
        assert!(
            matches!(
                snapshot.receive_point(1, &receiving),
                Err(NGError::DataAdmission)
            ),
            "field {field}"
        );
        assert_eq!(receiving.bytes(), 0);
        drop(pressure);
        let observed = snapshot
            .receive_point(1, &receiving)?
            .ok_or("selected sample absent")?;
        let retained = receiving.bytes();
        assert!(retained >= 18_000, "field {field}");
        let expected = snapshot
            .telemetry
            .get(&1)
            .ok_or("source sample absent")?
            .sample
            .clone();
        assert_eq!(observed, expected);
        let received = BackingOwner::new(observed, receiving.clone());
        let alias = receiving.clone();
        drop(snapshot);
        drop(expected);
        drop(text);
        drop(bytes);
        assert_eq!(received.point_id, 1);
        drop(receiving);
        drop(received);
        assert!(original.used_bytes() >= baseline + retained);
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}
