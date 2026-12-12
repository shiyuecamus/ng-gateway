//! Shared output ceilings, borrowed samples and exact wire-contract regression cases.
use super::*;
use crate::{
    mapping::control::MappingControl,
    payload::{
        build_context, compiled::CompiledUplinkPayload, PayloadBuffer, UplinkEventKind,
        UplinkPayloadConfig,
    },
};
use ng_gateway_models::{sample::PointSample, value::NGValue};
use ng_gateway_sdk::{
    delivery_view::DeliveryView,
    error::{NorthwardError, NorthwardResult},
    northward::{
        model::{PointSnapshot, TelemetryData},
        runtime_api::{PointChanges, PointList, ScopeChanges},
        NorthwardData,
    },
};
use serde_json::Map;

use std::{
    error::Error,
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

/// Observe enrichment calls without supplying host metadata, authority or persistence.
#[derive(Default)]
struct Runtime {
    calls: AtomicUsize,
}
impl NorthwardRuntimeApi for Runtime {
    fn get_point_meta(&self, _: i32) -> NorthwardResult<Option<PointSnapshot>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }
    fn get_point_meta_by_path(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }
    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
        Err(NorthwardError::NotConnected)
    }
    fn list_point_meta(&self) -> NorthwardResult<PointList> {
        Ok(PointList::Local(Vec::new()))
    }
    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
        Err(NorthwardError::NotConnected)
    }
}

/// Preserve all four modes while refusing the first chunk which exceeds the actual receiver.
#[test]
fn all_four_formats_obey_exact_and_one_byte_short_output_ceilings() -> Result<(), Box<dyn Error>> {
    let data = NorthwardData::Telemetry(TelemetryData::new(
        1,
        "device",
        vec![PointSample::observed(
            1,
            Arc::from("large"),
            NGValue::Int128(i128::MAX),
            Utc::now(),
        )],
    ));
    let runtime: Arc<dyn NorthwardRuntimeApi> = Arc::new(Runtime::default());
    let view = DeliveryView::from_data(&data);
    let ctx = build_context(
        1,
        &Arc::from("app"),
        &Arc::from("pulsar"),
        UplinkEventKind::Telemetry,
        view,
        &runtime,
        MappingControl::default(),
    )
    .ok_or("context")?;
    let modes = [
        UplinkPayloadConfig::EnvelopeJson,
        UplinkPayloadConfig::Kv { include_meta: true },
        UplinkPayloadConfig::TimeseriesRows { include_meta: true },
        UplinkPayloadConfig::MappedJson {
            limits: Default::default(),
            config: [("selected".into(), "device.name".into())]
                .into_iter()
                .collect(),
        },
    ];
    for mode in modes {
        let compiled = CompiledUplinkPayload::compile(&mode, &MappingControl::default())?;
        let mut expected = Vec::new();
        compiled.encode(&ctx, view, runtime.as_ref(), &mut expected)?;
        let mut exact = PayloadBuffer::new(expected.len());
        compiled.encode(&ctx, view, runtime.as_ref(), &mut exact)?;
        assert_eq!(exact.as_ref(), expected);
        let limit = expected.len().checked_sub(1).ok_or("empty output")?;
        let mut bounded = PayloadBuffer::new(limit);
        let error = compiled.encode(&ctx, view, runtime.as_ref(), &mut bounded);
        assert!(
            matches!(error, Err(EncodeError::Json(ref json)) if json.io_error_kind() == Some(StdErrorKind::FileTooLarge))
        );
        assert!(matches!(
            error.map_err(NorthwardError::from),
            Err(NorthwardError::UnsentPayloadTooLarge)
        ));
        assert!(bounded.as_ref().len() <= limit);
        let mut recovered = PayloadBuffer::new(expected.len());
        compiled.encode(&ctx, view, runtime.as_ref(), &mut recovered)?;
        assert_eq!(recovered.as_ref(), expected);
    }
    Ok(())
}

/// The receiving writer's original error wins before row metadata work or Vec expansion.
#[test]
fn refused_row_receiver_stops_before_any_sample_enrichment() -> Result<(), Box<dyn Error>> {
    struct Refuse;
    impl Write for Refuse {
        fn write(&mut self, _: &[u8]) -> StdResult<usize> {
            Err(StdErrorKind::OutOfMemory.into())
        }
        fn flush(&mut self) -> StdResult<()> {
            Ok(())
        }
    }
    let runtime = Runtime::default();
    let data = NorthwardData::Telemetry(TelemetryData::new(
        1,
        "device",
        (0..1024)
            .map(|id| PointSample::observed(id, Arc::from("point"), NGValue::Int32(id), Utc::now()))
            .collect(),
    ));
    let error = encode_uplink(
        NorthwardUplinkFormat::TimeseriesRows { include_meta: true },
        "pulsar",
        1,
        "app",
        DeliveryView::from_data(&data),
        &runtime,
        &mut Refuse,
    )
    .err()
    .ok_or("receiver accepted output")?;
    assert_eq!(runtime.calls.load(Ordering::Relaxed), 0);
    assert!(matches!(
        NorthwardError::from(error),
        NorthwardError::MemoryAdmission {
            kind: StdErrorKind::OutOfMemory
        }
    ));
    Ok(())
}

/// Observe sample-key aliases during real serialization without an allocator shim.
struct ObserveKey {
    key: Arc<str>,
    maximum: usize,
    bytes: Vec<u8>,
}
impl Write for ObserveKey {
    fn write(&mut self, value: &[u8]) -> StdResult<usize> {
        self.maximum = self.maximum.max(Arc::strong_count(&self.key));
        self.bytes.extend_from_slice(value);
        Ok(value.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

/// KV and rows must serialize their original samples, not a cloned PointSample collection.
#[test]
fn kv_and_rows_keep_samples_borrowed_through_the_receiving_writer() -> Result<(), Box<dyn Error>> {
    let key: Arc<str> = Arc::from("point");
    let data = NorthwardData::Telemetry(TelemetryData::new(
        1,
        "device",
        vec![PointSample::observed(
            1,
            Arc::clone(&key),
            NGValue::Int32(7),
            Utc::now(),
        )],
    ));
    for format in [
        NorthwardUplinkFormat::Kv { include_meta: true },
        NorthwardUplinkFormat::TimeseriesRows { include_meta: true },
    ] {
        let mut sink = ObserveKey {
            key: Arc::clone(&key),
            maximum: 0,
            bytes: Vec::new(),
        };
        let original = Arc::strong_count(&key);
        encode_uplink(
            format,
            "pulsar",
            1,
            "app",
            DeliveryView::from_data(&data),
            &Runtime::default(),
            &mut sink,
        )?;
        assert_eq!(sink.maximum, original);
        let _: Value = serde_json::from_slice(&sink.bytes)?;
    }
    Ok(())
}

/// Preserve KV last-write-wins ordering and the complete latest exact numeric sample.
#[test]
fn duplicate_kv_keys_keep_the_last_complete_sample() -> Result<(), Box<dyn Error>> {
    let data = NorthwardData::Telemetry(TelemetryData::new(
        1,
        "device",
        vec![
            PointSample::observed(1, Arc::from("same"), NGValue::Int32(7), Utc::now()),
            PointSample::observed(9, Arc::from("same"), NGValue::Int128(i128::MAX), Utc::now()),
        ],
    ));
    let mut bytes = PayloadBuffer::new(16384);
    encode_uplink(
        NorthwardUplinkFormat::Kv {
            include_meta: false,
        },
        "pulsar",
        1,
        "app",
        DeliveryView::from_data(&data),
        &Runtime::default(),
        &mut bytes,
    )?;
    let value: Value = serde_json::from_slice(bytes.as_ref())?;
    assert_eq!(value["values"].as_object().map(Map::len), Some(1));
    assert_eq!(value["values"]["same"]["pointId"], 9);
    assert_eq!(value["values"]["same"]["value"], i128::MAX.to_string());
    assert!(value["values"]["same"].get("sourceQuality").is_some());
    Ok(())
}
