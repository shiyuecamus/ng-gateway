//! Runtime control resolution, admission and cancellation fixtures.
use super::*;
use crate::{
    auth::tests::Fixture as TestsFixture, control::tests::Fixture, request_input_fixture,
    southward::ingress::tests::Fixture as IngressFixture,
};
use dashmap::DashMap;
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_domain::{
    domain::control_request::ControlTargetExpectation,
    settings::{ControlSettings, Southward},
};
use ng_gateway_models::control::phase::ControlSendPhase;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::{engineering, revocation, southward::types::Status};
use sea_orm::ConnectionTrait;
use serde_json::{json, Value};
use std::{error::Error, io::Result as StdResult};
use tempfile::TempDir;
use tokio::{runtime::Handle, sync::oneshot};

pub(super) fn bounded_json(value: &impl Serialize, maximum: u64) -> NGResult<Value> {
    let mut writer = RequestBytes {
        bytes: Vec::new(),
        limit: usize::try_from(maximum)?,
        exhausted: false,
    };
    serde_json::to_writer(&mut writer, value).map_err(|error| {
        if writer.exhausted {
            NGError::ResourceExhausted("Control JSON bytes".into())
        } else {
            NGError::ConfigurationError(error.to_string())
        }
    })?;
    Ok(serde_json::from_slice(&writer.bytes)?)
}

impl ControlRuntime {
    /// Bind the existing cancellation behavior fixture to the actual typed HTTP boundary.
    pub(crate) async fn cancel_operation_fixture(
        &self,
        id: OperationId,
        request: CancelControlRequest,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<ControlOperation> {
        let input = request_input_fixture::input(&self.coordinator.original, || request)
            .map_err(|_| NGError::ServiceUnavailable)?;
        self.cancel_operation(id, input, principal)
            .await
            .into_parts()
            .value
    }
}

#[derive(Debug)]
struct RenamedDevice {
    id: i32,
    name: &'static str,
}

impl RuntimeDevice for RenamedDevice {
    fn id(&self) -> i32 {
        self.id
    }
    fn device_name(&self) -> &str {
        self.name
    }
    fn device_type(&self) -> &str {
        "test"
    }
    fn channel_id(&self) -> i32 {
        1
    }
    fn status(&self) -> Status {
        Status::Enabled
    }
}

#[tokio::test]
async fn control_resolution_refuses_stale_paths_and_same_channel_name_swaps(
) -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?;
    let source = IngressFixture::delivery_source(&budget)?;
    let index = source.manager.runtime_index();
    let id = DeviceId::try_from(10)?;
    let other = DeviceId::try_from(11)?;
    for (name, raw) in [("device", 10), ("other", 11)] {
        index.device_name_index.insert(Arc::from(name), raw);
    }
    let (resolved, selected) = index.resolve_device_identity(None, Some("device"))?;
    assert_eq!(resolved, id);
    assert_eq!(index.resolve_device_identity(Some(id), None)?.0, id);
    assert_eq!(
        index.resolve_device_identity(Some(id), Some("device"))?.0,
        id
    );
    assert!(Arc::ptr_eq(
        &selected,
        &index.devices.get(&10).ok_or("device")?.config
    ));
    for (identity, name) in [
        (None, None),
        (Some(id), Some("other")),
        (None, Some("absent")),
    ] {
        assert!(matches!(
            index.resolve_device_identity(identity, name),
            Err(NGError::ControlTargetRejected(_))
        ));
    }
    let point = Arc::clone(&index.point_entries_by_id.get(&7).ok_or("point")?.point);
    index.upsert_point_entry("channel", &selected, &point, None);
    let bound = index.control_point(id, "point-7").ok_or("bound point")?;
    assert!(Arc::ptr_eq(&point, &bound.point));
    assert!(index.control_point(other, "point-7").is_none());
    let path = index
        .point_id_by_path
        .iter()
        .find(|row| *row.value() == 7)
        .ok_or("point path")?
        .key()
        .clone();
    index.point_id_by_path.insert(path, 9);
    assert!(index.control_point(id, "point-7").is_none());
    index.control_driver(id, &selected, Some("device"))?;
    let publishing = index.publication.lock().await;
    assert_eq!(
        index.resolve_device_identity(Some(id), Some("device"))?.0,
        id
    );
    assert_eq!(index.resolve_device_identity(None, Some("device"))?.0, id);
    drop(publishing);
    let changing = index
        .channel_gate(selected.channel_id())
        .write_owned()
        .await;
    let installing = index.install.write().await;
    assert!(matches!(
        index.resolve_device_identity(Some(id), Some("device")),
        Err(NGError::ServiceUnavailable)
    ));
    for (raw, name) in [(10, "other"), (11, "device")] {
        index
            .devices
            .get_mut(&raw)
            .ok_or("installed device")?
            .config = Arc::new(RenamedDevice { id: raw, name });
        index.device_name_index.insert(Arc::from(name), raw);
    }
    drop((installing, changing));
    assert_eq!(
        index.resolve_device_identity(None, Some("device"))?.0,
        other
    );
    assert!(matches!(
        index.control_driver(id, &selected, Some("device")),
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        index.control_driver(id, &selected, None),
        Err(NGError::ConfigurationConflict(_))
    ));
    Ok(())
}

#[test]
fn typed_binary_intent_keeps_its_projection_and_original_json_quota() -> NGResult<()> {
    let expected_target = ControlTargetExpectation::default();
    let oversized = ControlRequest::PointWrite {
        point_id: 33.try_into()?,
        value: ControlValue::Typed(NGValue::Binary(vec![0xab; 1024 * 1024].into())),
    };
    let intent = ClientIntent {
        request: &oversized,
        timeout_ms: None,
        expected_configuration_revision: None,
        expected_target: &expected_target,
    };
    assert!(matches!(
        bounded_json(&intent, 65536),
        Err(NGError::ResourceExhausted(_))
    ));
    let request = ControlRequest::PointWrite {
        point_id: 33.try_into()?,
        value: ControlValue::Typed(NGValue::Binary(vec![0, 0xab, 0xff].into())),
    };
    let intent = ClientIntent {
        request: &request,
        ..intent
    };
    let projected = bounded_json(&intent, 65536)?;
    assert_eq!(projected["request"]["value"]["encoding"], "typed");
    assert_eq!(projected["request"]["value"]["value"], "00abff");
    Ok(())
}

#[test]
fn action_evidence_includes_both_serialized_aliases_and_hex_expansion() -> NGResult<()> {
    let text = NGValue::String(Arc::from("x".repeat(8192)));
    let alias = text.clone();
    assert!(text.shares_backing(&alias));
    assert!(matches!(
        action_payload_bytes(0, &text, &alias, 12288),
        Err(NGError::ResourceExhausted(_))
    ));
    let small = NGValue::String(Arc::from("x".repeat(83)));
    let used = action_payload_bytes(15, &small, &small, 12288)?;
    assert_eq!(used, 181);
    let bytes = NGValue::Binary(vec![0xab; 3].into());
    assert_eq!(action_payload_bytes(used, &bytes, &bytes, 193)?, 193);
    assert!(matches!(
        action_payload_bytes(used, &bytes, &bytes, 192),
        Err(NGError::ResourceExhausted(_))
    ));
    assert!(matches!(
        action_payload_bytes(usize::MAX, &text, &alias, usize::MAX),
        Err(NGError::ResourceExhausted(_))
    ));
    Ok(())
}

#[test]
fn borrowed_snapshot_keeps_projection_and_denies_logical_wire_expansion() -> NGResult<()> {
    let logical = NGValue::String(Arc::from("\0中文"));
    let wire = logical.clone();
    let action = |logical: NGValue, wire: NGValue| -> NGResult<ResolvedControlTarget> {
        Ok(ResolvedControlTarget::ParameterAction {
            action_id: 7.try_into()?,
            action_name: "Bounded action".into(),
            command: "set".into(),
            parameters: vec![Parameter {
                key: "text".into(),
                logical: logical.try_into()?,
                wire: wire.try_into()?,
            }],
        })
    };
    let snapshot = action(logical, wire)?;
    let expected = json!({"kind":"parameter_action","input":{"actionId":7,"actionName":"Bounded action",
        "command":"set","parameters":[{"key":"text","logical":{"dataType":11,"value":"\0中文"},
        "wire":{"dataType":11,"value":"\0中文"}}]}});
    let exact = u64::try_from(serde_json::to_vec(&expected)?.len())?;
    assert_eq!(bounded_json(&snapshot, exact)?, expected);
    assert!(matches!(
        bounded_json(&snapshot, exact - 1),
        Err(NGError::ResourceExhausted(_))
    ));
    let expanded = NGValue::String(Arc::from("x".repeat(48 * 1024)));
    let snapshot = action(expanded.clone(), expanded)?;
    assert!(matches!(
        bounded_json(&snapshot, 65536),
        Err(NGError::ResourceExhausted(_))
    ));
    Ok(())
}

#[test]
fn request_writer_rejects_before_append_and_caps_growth() -> StdResult<()> {
    let mut writer = RequestBytes {
        bytes: Vec::new(),
        limit: 13,
        exhausted: false,
    };
    for _ in 0..13 {
        writer.write_all(b"x")?;
        assert!(writer.bytes.capacity() <= writer.limit);
    }
    assert!(writer.write_all(b"x").is_err());
    assert_eq!(writer.bytes, b"xxxxxxxxxxxxx");
    assert!(writer.exhausted);
    Ok(())
}

#[tokio::test]
async fn resolves_persisted_action_device() -> Result<(), Box<dyn Error>> {
    let auth = TestsFixture::new().await?;
    let fixture = Fixture::with_database(
        ControlSettings::default(),
        TempDir::new()?,
        auth.repository(),
        auth.db.clone(),
        auth.original_runtime.clone(),
    )
    .await?;
    let db = fixture.database();
    db.execute_unprepared(
        "INSERT INTO action(id,device_id,name,command,inputs,target) VALUES(41,7,'fixture','set','[]',json_object('kind','parameters'))",
    )
    .await?;

    let metrics = Arc::new(NGMetricsHub::new()?);
    let handle = Handle::current();
    let southward = Arc::new(NGSouthwardManager::new(
        Default::default(),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        auth.original_runtime.clone().into(),
        handle.clone(),
    )?);
    let northward = NGNorthwardManager::new(
        Default::default(),
        metrics,
        Arc::clone(&southward),
        auth.repository().app_extensions(),
        handle,
        Default::default(),
    )?;
    let authority = Arc::clone(&auth.service);
    let runtime = ControlRuntime::new(
        authority,
        Arc::clone(&fixture.coordinator),
        ControlPersistence {
            authorities: fixture.repository().control_authority(),
            driver_artifacts: fixture.repository().driver_artifacts(),
            actions: fixture.repository().control_actions(),
            activation: fixture.repository().channel_activation(),
        },
        southward,
        northward,
    );
    let request = |action_id: i32| {
        request_input_fixture::input(&fixture.coordinator.original, || ControlRequest::Action {
            action_id: action_id.try_into().expect("fixture action"),
            params: Value::Null,
        })
    };
    let present = request(41)?;
    let direct = request_input_fixture::input(&fixture.coordinator.original, || {
        ControlRequest::PointWrite {
            point_id: 7.try_into().expect("positive fixture point"),
            value: ControlValue::Typed(NGValue::Int32(17)),
        }
    })?;
    let index = runtime.southward.runtime_index();
    let install = index.install.write().await;
    let point_during = runtime
        .resolve_device(&direct, direct.storage_credit())
        .await;
    let action_during = runtime
        .resolve_device(&present, present.storage_credit())
        .await;
    drop(install);
    assert!(matches!(
        runtime
            .resolve_device(&direct, direct.storage_credit())
            .await,
        Err(NGError::PointWriteRejected {
            kind: WritePointErrorKind::NotFound,
            ..
        })
    ));
    assert_eq!(
        (
            matches!(point_during, Err(NGError::ServiceUnavailable)),
            matches!(action_during, Err(NGError::ServiceUnavailable))
        ),
        (true, true),
        "a missing row during index replacement is transient"
    );
    assert!(matches!(
        runtime.resolve_device(&present, present.storage_credit()).await,
        Err(NGError::ConfigurationError(reason)) if reason == "Control device is unavailable"
    ));
    let budget = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?;
    let models = IngressFixture::delivery_source(&budget)?;
    let fixtures = models.manager.runtime_index();
    let (_, device) = fixtures.devices.remove(&10).ok_or("device")?;
    let live = Arc::clone(&device.config);
    index.devices.insert(10, device);
    index.point_entries_by_id.insert(
        7,
        Arc::clone(fixtures.point_entries_by_id.get(&7).ok_or("point")?.value()),
    );
    let (point_device, bound) = runtime
        .resolve_device(&direct, direct.storage_credit())
        .await?;
    assert_eq!(i32::from(point_device), 10);
    assert!(Arc::ptr_eq(&live, &bound));
    let channel = live.channel_id();
    let other = channel.checked_add(1).ok_or("fixture channel")?;
    let installed = index.channel_gate(channel);
    let changing = index.channel_gate(other).write_owned().await;
    let install = index.install.write().await;
    let unrelated = runtime
        .resolve_device(&direct, direct.storage_credit())
        .await;
    let named = index.resolve_device_identity(Some(point_device), Some(live.device_name()));
    let same = installed.write_owned().await;
    let replaced = runtime
        .resolve_device(&direct, direct.storage_credit())
        .await;
    let displaced = index.resolve_device_identity(Some(point_device), Some(live.device_name()));
    drop((same, install, changing));
    assert!(matches!(replaced, Err(NGError::ServiceUnavailable)));
    assert!(matches!(displaced, Err(NGError::ServiceUnavailable)));
    assert!(
        unrelated.is_ok_and(|(id, device)| id == point_device && Arc::ptr_eq(&device, &live)),
        "an unrelated installation rejected a stable point by id"
    );
    assert!(
        named.is_ok_and(|(id, device)| id == point_device && Arc::ptr_eq(&device, &live)),
        "an unrelated installation rejected a stable named device"
    );
    let (_, mut device) = index.devices.remove(&10).ok_or("device")?;
    index.point_entries_by_id.remove(&7);
    device.config = Arc::new(RenamedDevice {
        id: 7,
        name: "persisted",
    });
    let original = Arc::clone(&device.config);
    runtime.southward.runtime_index().devices.insert(7, device);
    let (id, selected) = runtime
        .resolve_device(&present, present.storage_credit())
        .await?;
    assert_eq!(id, 7.try_into()?);
    assert!(Arc::ptr_eq(&selected, &original));
    let absent = request(42)?;
    assert!(matches!(
        runtime.resolve_device(&absent, absent.storage_credit()).await,
        Err(NGError::ConfigurationError(reason)) if reason == "Control action does not exist"
    ));

    fixture.coordinator.shutdown().await?;
    auth.service.stop().await?;
    auth.close_database().await?;
    Ok(())
}

#[tokio::test]
async fn duplicate_is_queryable_while_the_only_execution_slot_is_occupied_and_runtime_is_offline(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::with_settings(ControlSettings {
        max_pending: 1,
        ..Default::default()
    })
    .await?;
    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        }
        .into(),
        Handle::current(),
    )?);
    let northward = NGNorthwardManager::new(
        Arc::new(DashMap::new()),
        metrics,
        Arc::clone(&southward),
        fixture.repository().app_extensions(),
        Handle::current(),
        Default::default(),
    )?;
    let auth_fixture = TestsFixture::new().await?;
    let authority = Arc::clone(&auth_fixture.service);
    let runtime = ControlRuntime::new(
        authority,
        Arc::clone(&fixture.coordinator),
        ControlPersistence {
            authorities: fixture.repository().control_authority(),
            driver_artifacts: fixture.repository().driver_artifacts(),
            actions: fixture.repository().control_actions(),
            activation: fixture.repository().channel_activation(),
        },
        southward,
        northward,
    );
    let request = ControlRequest::PointWrite {
        point_id: 33.try_into()?,
        value: ControlValue::Json(json!(true)),
    };
    let mut launch = fixture.launch("one-slot", false, Duration::from_secs(5));
    launch.registration.client_request =
        OriginalIntent::try_from(serde_json::to_string(&ClientIntent {
            request: &request,
            timeout_ms: Some(5000),
            expected_configuration_revision: None,
            expected_target: &ControlTargetExpectation::default(),
        })?)?;
    let duplicate_receiving = launch.input_credit.clone();
    let (release_tx, release_rx) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(launch, |context| async move {
            context
                .before_send(ControlSendPhase::ParameterWrite)
                .await?;
            release_rx
                .await
                .map_err(|_| DriverError::ExecutionError("Fixture owner lost".into()))?;
            Ok(ControlOutcome::ServiceAccepted { response: None })
        })
        .await?;
    let caller = ControlCaller {
        broker: None,
        user: None,
        principal: "app:1".into(),
        scope: "test".into(),
        idempotency_key: "one-slot".parse()?,
        timeout_ms: Some(5000),
        expected_configuration_revision: None,
        expected_target: ControlTargetExpectation::default(),
        received_at: Instant::now(),
    };
    let duplicate = runtime
        .submit_resolved(request, caller, None, duplicate_receiving)
        .await?;
    assert_eq!(duplicate.operation_id, operation.operation_id);
    let status_receiving = DataLease::from(ByteLease::new(fixture.coordinator.original.clone()));
    assert_eq!(
        fixture
            .coordinator
            .status(&status_receiving)?
            .active_operations,
        1
    );
    release_tx
        .send(())
        .map_err(|_| "Fixture no longer owns execution")?;
    fixture.coordinator.shutdown().await?;
    auth_fixture.service.stop().await?;
    Ok(())
}
