//! Exercise real Modbus control packets under the original durable Core grant.

use super::{
    operation, topology_input, ChannelSampleIngress, Fixture, NativeObject, NativeOperation,
};
use crate::{
    auth::tests::Fixture as TestsFixture,
    control::{tests::Fixture as ControlFixture, ControlCoordinator},
    control_runtime::{ControlPersistence, ControlRuntime},
    northward::manager::NGNorthwardManager,
    request_input_fixture,
    southward::{
        bus::SouthwardDataBus, ingress::tests, loader::SouthwardLoader, NGSouthwardManager,
    },
};
use control_request::ControlRequest as ControlRequestControlRequest;
use dashmap::{try_result::TryResult, DashMap};
use ng_gateway_common::{log::control::LogControlRuntime, metrics::NGMetricsHub};
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    domain::{
        control::{
            target::{Parameter, Resolution, ResolvedControlTarget, Scalar},
            ControlRouteProposal, ControlVerification,
        },
        control_request::{self, ControlCaller, ControlTargetExpectation, ControlValue},
        driver::{DriverArtifactIdentity, NewDriver},
        native_artifact::NativeImageLimits,
    },
    enums::common::{AccessMode, CollectionType, SourceType},
    lifecycle::installation::RuntimePaths,
    ports::channel_activation::ActivationUpdate,
    settings::{ControlSettings, LoggingControl, Southward},
};
use ng_gateway_models::{
    control::{
        binding::{ControlFootprint, PhysicalAuthorityId},
        phase::ControlSendPhase,
        state::ControlOperationState,
    },
    identity::{BindingRevision, OperationId},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_native::{
    plugin_identity::resident::{NativeImageRegistry, ResidentImage},
    southward_control::{ControlAuthority, ControlInvocation, ControlRequest},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
    execution::ProcessMemory,
};
use ng_gateway_sdk::{
    engineering,
    error::DriverError,
    ingress::{IngressGeneration, SampleIngress},
    revocation,
    southward::{
        model::{ActionModel, PointModel},
        types::Status,
    },
};
use ng_gateway_test_support::{
    sqlite,
    sqlite_rows::{statement, ConfigurationRow},
};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};
use serde_json::json;
use std::{
    env,
    error::Error,
    path::PathBuf,
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Handle,
    time::{self, timeout, Instant as TimeInstant},
};
use uuid::Uuid;

enum Command {
    Point(Shared<NativeObject>, NGValue),
    Action(Shared<NativeObject>, [NGValue; 2]),
}

impl Command {
    fn parameters(&self) -> Option<[(&'static str, &NGValue); 2]> {
        match self {
            Self::Point(_, _) => None,
            Self::Action(_, [first, second]) => Some([("primary", first), ("secondary", second)]),
        }
    }

    fn request<'a>(
        &'a self,
        device: &'a NativeObject,
        parameters: &'a [(&'a str, &'a NGValue)],
    ) -> ControlRequest<'a> {
        ControlRequest {
            generation: 1,
            device,
            invocation: match self {
                Self::Point(point, value) => ControlInvocation::Point { point, value },
                Self::Action(action, _) => ControlInvocation::Action { action, parameters },
            },
        }
    }
}

#[derive(Clone, Copy)]
enum Authority {
    Current,
    WrongPhysicalRange,
    Revoked,
}

struct Installed<'a> {
    point: &'a PointModel,
    action: &'a ActionModel,
    artifact: DriverArtifactIdentity,
    original: ControlFixture,
    instance: Shared<NativeObject>,
    device: Shared<NativeObject>,
    ingress: Arc<ChannelSampleIngress>,
    generation: IngressGeneration,
    revision: BindingRevision,
}

impl Installed<'_> {
    async fn launch(
        &self,
        id: u64,
        key: &str,
        command: Command,
        authority: Authority,
    ) -> Result<OperationId, Box<dyn Error>> {
        let original = &self.original;
        let mut launch = original.launch(key, false, Duration::from_secs(8));
        let limits = *original.coordinator.capacity();
        let parameters = command.parameters();
        let request = command.request(&self.device, parameters.as_slice().as_flattened());
        let resolved = self.instance.resolve_control_binding(
            &request,
            ControlAuthority {
                id: launch.target.binding.authority_id,
                max_footprints: limits.max_footprints,
                max_binding_bytes: usize::try_from(limits.max_binding_bytes)?,
            },
            &launch.input_credit,
        )?;
        let mut binding = resolved.transfer(&launch.input_credit)?;
        if matches!(authority, Authority::WrongPhysicalRange) {
            binding.footprints = vec![ControlFootprint::Range {
                space: "modbus:unit:1:holding-registers".into(),
                start: 126,
                end_exclusive: 127,
            }];
        }
        // Bind the same IPC objects, ordered logical values and artifact that the
        // independent peer will observe. A fixture's default device is unrelated.
        let target = match &command {
            Command::Point(_, value) => {
                let logical = Scalar::try_from(value.clone())?;
                ResolvedControlTarget::Point {
                    point_id: self.point.id.try_into()?,
                    point_key: self.point.key.clone(),
                    point_name: self.point.name.clone(),
                    wire: logical.clone(),
                    logical,
                }
            }
            Command::Action(_, values) => {
                assert_eq!(self.action.inputs.len(), values.len());
                let mut parameters = Vec::with_capacity(values.len());
                for (input, value) in self.action.inputs.iter().zip(values) {
                    let logical = Scalar::try_from(value.clone())?;
                    parameters.push(Parameter {
                        key: input.key.clone(),
                        wire: logical.clone(),
                        logical,
                    });
                }
                ResolvedControlTarget::ParameterAction {
                    action_id: self.action.id.try_into()?,
                    action_name: self.action.name.clone(),
                    command: self.action.command.clone(),
                    parameters,
                }
            }
        };
        launch.registration.client_request = sqlite::intent(&serde_json::to_value(&target)?);
        launch.registration.target_snapshot = Arc::new(Resolution {
            channel_id: 1.try_into()?,
            device_id: self.point.device_id.try_into()?,
            channel_name: "native-modbus".into(),
            device_name: "device".into(),
            driver_artifact: self.artifact.clone(),
            association: self.generation,
            protocol_binding: None,
            target,
        });
        launch.registration.binding = binding.clone();
        launch.registration.device_id = 10i32.try_into().expect("valid fixture device_id");
        launch.registration.authority_binding_revision = self.revision;
        launch.target.binding = binding;
        launch.target.device_id = 10i32.try_into().expect("valid fixture device_id");
        launch.target.authority_binding_revision = self.revision;
        launch.target.generation = self.generation;
        let ingress = Arc::clone(&self.ingress);
        let generation = self.generation;
        launch.check_authority = Arc::new(move || {
            if matches!(authority, Authority::Revoked)
                || ingress.generation().ok() != Some(generation)
            {
                return Err(DriverError::ControlAuthorityRevoked);
            }
            Ok(())
        });
        let instance = self.instance.clone();
        let device = self.device.clone();
        let registered = original
            .coordinator
            .launch(launch, move |context| async move {
                let parameters = command.parameters();
                let request = command.request(&device, parameters.as_slice().as_flattened());
                NativeOperation::execute_southward_control(
                    &instance,
                    operation(id),
                    &request,
                    context,
                    limits,
                )
                .await
            })
            .await?;
        Ok(registered.operation_id)
    }

    async fn check_dispatch(
        &self,
        id: OperationId,
        phase: ControlSendPhase,
    ) -> Result<(), Box<dyn Error>> {
        let read = self.original.receiving()?;
        let (operation, events) = self
            .original
            .repository()
            .control_history()
            .read_snapshot(id, &read)
            .await?
            .ok_or("native wire request has no durable operation")?;
        assert_eq!(operation.state, ControlOperationState::Dispatching);
        assert_eq!(operation.phase, Some(phase));
        let resolved = &operation.target_snapshot.resolution;
        assert_eq!(i32::from(resolved.device_id), self.point.device_id);
        assert_eq!(resolved.association, self.generation);
        assert_eq!(resolved.driver_artifact, self.artifact);
        match (&resolved.target, phase) {
            (ResolvedControlTarget::Point { point_id, .. }, ControlSendPhase::ParameterWrite) => {
                assert_eq!(i32::from(*point_id), self.point.id)
            }
            (
                ResolvedControlTarget::ParameterAction {
                    action_id,
                    parameters,
                    ..
                },
                ControlSendPhase::Action,
            ) => {
                assert_eq!(i32::from(*action_id), self.action.id);
                assert!(parameters
                    .iter()
                    .map(|p| p.key.as_str())
                    .eq(["primary", "secondary"]));
            }
            _ => return Err("unexpected durable native target".into()),
        }
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    event.previous_state == Some(ControlOperationState::Registered)
                        && event.state == ControlOperationState::Dispatching
                        && event.phase == Some(phase)
                })
                .count(),
            1
        );
        Ok(())
    }
}

pub(super) async fn verify(
    fixture: &Fixture,
    instance: &Shared<NativeObject>,
    device: &Shared<NativeObject>,
    [point, action]: [&Shared<NativeObject>; 2],
    (point_model, action_model): (&PointModel, &ActionModel),
    image: &ResidentImage,
    peer: &mut TcpStream,
) -> Result<(), Box<dyn Error>> {
    let original = ControlFixture::with_settings(ControlSettings::default()).await?;
    let database = original.database();
    let authorities = original.repository().control_authority();
    let limits = original.coordinator.capacity();
    let registration = original.launch(
        "verify-native-engineering-route",
        false,
        Duration::from_secs(8),
    );
    let authority_id = registration.target.binding.authority_id;
    let authority_budget = registration.input_credit.clone();
    drop(registration);
    assert_eq!(point_model.device_id, action_model.device_id);
    let probe = image.driver_metadata(SourceType::BuiltIn)?;
    let checksum = image.checksum();
    assert_eq!(probe.checksum, checksum);
    let artifact = DriverArtifactIdentity {
        checksum: probe.checksum,
        driver_type: probe.driver_type,
        version: probe.version,
        boot_contract: probe.boot_contract,
        sdk_version: probe.sdk_version,
        os_type: probe.os_type.into(),
        os_arch: probe.os_arch.into(),
        size: probe.size,
    };
    artifact.validate()?;
    let artifact_path = image
        .source_path()
        .to_str()
        .ok_or("native artifact path is not UTF-8")?;
    database.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE driver SET name='modbus', driver_type='modbus', path=?, checksum=?, size=? WHERE id=1",
        vec![artifact_path.into(), checksum.into(), artifact.size.into()],
    )).await?;
    let channel_config = json!({
        "connection": {"kind": "tcp", "host": "127.0.0.1", "port": peer.local_addr()?.port()},
        "byteOrder": 0, "wordOrder": 0
    })
    .to_string();
    database
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE channel SET driver_config=? WHERE id=1",
            vec![channel_config.into()],
        ))
        .await?;
    database.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(10,1,'device','fixture','{\"slaveId\":1}')",
    )).await?;
    let route = authorities
        .propose_route(
            ControlRouteProposal {
                authority_id,
                channel_id: 1.try_into()?,
                device_id: 10.try_into()?,
                expected_revision: None,
                route_snapshot: json!({"artifactSha256":checksum,"protocol":"modbus","unit":1}),
            },
            "engineer:1",
            "Isolated actual Modbus socket",
            limits,
            &authority_budget,
        )
        .await?;
    let verified = authorities
        .verify_route(
            10.try_into()?,
            route.revision,
            ControlVerification {
                principal: "engineer:1".into(),
                reason: "Same-image Modbus loopback route".into(),
                evidence: json!({"artifactSha256":checksum,"unit":1}),
            },
            limits,
            &authority_budget,
        )
        .await?;
    assert_eq!(verified.authority_id, authority_id);
    let installed = Installed {
        point: point_model,
        action: action_model,
        artifact,
        original,
        instance: instance.clone(),
        device: device.clone(),
        ingress: Arc::clone(&fixture.ingress),
        generation: fixture.ingress.generation()?,
        revision: verified.revision,
    };
    let native_point = || Command::Point(point.clone(), NGValue::UInt16(0xD00D));
    let accepted = installed
        .launch(18, "modbus-c-point", native_point(), Authority::Current)
        .await?;
    let packet = read_write(peer, 125, 0xD00D).await?;
    installed
        .check_dispatch(accepted, ControlSendPhase::ParameterWrite)
        .await?;
    peer.write_all(&packet).await?;
    let terminal = installed.original.finished(accepted).await?;
    assert_eq!(terminal.state, ControlOperationState::ServiceAccepted);

    for (id, key, authority) in [
        (
            19,
            "modbus-c-mismatched-claim",
            Authority::WrongPhysicalRange,
        ),
        (20, "modbus-c-revoked", Authority::Revoked),
    ] {
        let refused = installed.launch(id, key, native_point(), authority).await?;
        let terminal = installed.original.finished(refused).await?;
        assert_eq!(terminal.state, ControlOperationState::FailedBeforeDispatch);
        assert!(terminal.phase.is_none());
        assert!(
            timeout(Duration::from_millis(50), peer.read(&mut [0_u8; 1]))
                .await
                .is_err()
        );
    }

    let partial = installed
        .launch(
            21,
            "modbus-c-partial-action",
            Command::Action(
                action.clone(),
                [NGValue::UInt16(0x2525), NGValue::UInt16(0x2727)],
            ),
            Authority::Current,
        )
        .await?;
    let first = read_write(peer, 125, 0x2525).await?;
    installed
        .check_dispatch(partial, ControlSendPhase::Action)
        .await?;
    peer.write_all(&first).await?;
    let second = read_write(peer, 127, 0x2727).await?;
    assert_ne!(first[..2], second[..2]);
    installed
        .check_dispatch(partial, ControlSendPhase::Action)
        .await?;
    peer.write_all(&[second[0], second[1], 0, 0, 0, 3, 1, 0x86, 2])
        .await?;
    let terminal = installed.original.finished(partial).await?;
    assert_eq!(
        terminal.state,
        ControlOperationState::PartialServiceAccepted
    );
    let read = installed.original.receiving()?;
    let (_, history) = installed
        .original
        .repository()
        .control_history()
        .read_snapshot(partial, &read)
        .await?
        .ok_or("missing durable native partial-acceptance history")?;
    let evidence = history
        .iter()
        .find(|event| event.state == ControlOperationState::PartialServiceAccepted)
        .and_then(|event| event.evidence.as_ref())
        .and_then(|evidence| evidence.get("partialAcceptance"))
        .ok_or("missing durable native partial-acceptance evidence")?;
    assert_eq!(evidence["acceptedRequests"], json!(1));
    assert_eq!(evidence["rejectedRequests"], json!(1));
    assert_eq!(evidence["indeterminateRequests"], json!(0));
    assert_eq!(evidence["notAttemptedRequests"], json!(0));
    installed.original.coordinator.shutdown().await?;
    println!("OBSERVED_NATIVE_SOUTHWARD_CONTROL_EXECUTION\t{checksum}\t{accepted}\t{partial}\tgrant-visible-at-first-packet\texact-write-echo\twrong-claim-and-revocation-no-write\tpartial-action-one-accepted-one-rejected");
    Ok(())
}

async fn read_write(
    peer: &mut TcpStream,
    address: u16,
    value: u16,
) -> Result<[u8; 12], Box<dyn Error>> {
    let mut packet = [0_u8; 12];
    timeout(Duration::from_secs(5), peer.read_exact(&mut packet)).await??;
    let [address_high, address_low] = address.to_be_bytes();
    let [value_high, value_low] = value.to_be_bytes();
    assert_eq!(
        &packet[2..],
        &[
            0,
            0,
            0,
            6,
            1,
            6,
            address_high,
            address_low,
            value_high,
            value_low
        ]
    );
    Ok(packet)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the exact candidate's independently built Modbus image"]
async fn actual_core_modbus_control_records_its_grant_before_the_write(
) -> Result<(), Box<dyn Error>> {
    let path = PathBuf::from(
        env::var_os("NG_TEST_MODBUS_IMAGE").ok_or("missing the actual Modbus image")?,
    );
    let size = path.metadata()?.len();
    let original = ByteBudget::try_new(256 * 1024 * 1024)?;
    let auth = TestsFixture::with_original_runtime(original.clone()).await?;
    let principal = auth.ready().await?;
    let repository = auth.repository();
    let coordinator = ControlCoordinator::new(
        repository.control_operations(),
        ControlSettings::default(),
        original.clone(),
    )?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    coordinator
        .recover(repository.control_recovery().as_ref(), &receiving)
        .await?;

    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: size,
            max_image_bytes: size,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(original.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_driver(&path, SourceType::BuiltIn).await?;
    let driver = NewDriver {
        name: probe.name,
        description: probe.description,
        driver_type: probe.driver_type.clone(),
        source: SourceType::BuiltIn,
        version: probe.version.clone(),
        boot_contract: probe.boot_contract.clone(),
        sdk_version: probe.sdk_version.clone(),
        os_type: probe.os_type.into(),
        os_arch: probe.os_arch.into(),
        size: probe.size,
        path: path.to_str().ok_or("artifact path is not UTF-8")?.into(),
        checksum: probe.checksum.clone(),
        metadata: serde_json::to_value(probe.metadata)?,
    };
    let persisted = auth
        .repository()
        .driver_registrations()
        .register(driver, &receiving)
        .await?;
    let driver_id = persisted.id;
    let identity = DriverArtifactIdentity {
        checksum: persisted.checksum.clone(),
        driver_type: persisted.driver_type.clone(),
        version: persisted.version.clone(),
        boot_contract: persisted.boot_contract.clone(),
        sdk_version: persisted.sdk_version.clone(),
        os_type: persisted.os_type,
        os_arch: persisted.os_arch,
        size: persisted.size,
    };
    identity.validate()?;
    let drivers = Arc::new(DashMap::new());
    let loader = SouthwardLoader::new(
        Arc::clone(&drivers),
        images,
        Handle::current(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    assert_eq!(
        loader
            .load_driver_library(&path, persisted.id, persisted.source, &identity)
            .await?
            .checksum,
        identity.checksum
    );
    drop(persisted);
    let metrics = Arc::new(NGMetricsHub::new()?);
    let host = Handle::current();
    let manager = Arc::new(NGSouthwardManager::new(
        drivers,
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        host.clone(),
    )?);
    let northward = NGNorthwardManager::new(
        Arc::new(DashMap::new()),
        metrics,
        Arc::clone(&manager),
        repository.app_extensions(),
        host,
        Default::default(),
    )?;
    let authorities = repository.control_authority();
    let control = ControlRuntime::new(
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        Arc::clone(&coordinator),
        ControlPersistence {
            authorities: Arc::clone(&authorities),
            driver_artifacts: repository.driver_artifacts(),
            actions: repository.control_actions(),
            activation: repository.channel_activation(),
        },
        Arc::clone(&manager),
        Arc::clone(&northward),
    );

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let (mut channel, mut topology) = tests::desired_topology(125, Status::Enabled);
    channel.name = "native-control".into();
    channel.driver_id = driver_id;
    channel.collection_type = CollectionType::Collection.into();
    channel.period = Some(100);
    channel.driver_config = json!({
        "connection": {"kind":"tcp", "host":"127.0.0.1", "port":listener.local_addr()?.port()},
        "byteOrder":0, "wordOrder":0
    });
    topology[0].0.driver_config = Some(json!({"slaveId":1}));
    topology[0].1[0].data_type = DataType::UInt16;
    topology[0].1[0].access_mode = AccessMode::ReadWrite.into();
    topology[0].1[0].driver_config = json!({"functionCode":3,"address":125,"quantity":1});
    let transaction = auth.db.begin().await?;
    transaction.execute_raw(statement(
        "INSERT INTO channel(id,driver_id,name,collection_type,period,report_type,status,connection_policy,driver_config) VALUES(?,?,?,?,?,?,?,?,?)",
        [
            channel.id.into(), channel.driver_id.into(), channel.name.clone().into(),
            (channel.collection_type as i16).into(), channel.period.into(),
            (channel.report_type as i16).into(), (channel.status as i16).into(),
            serde_json::to_value(&channel.connection_policy)?.into(), channel.driver_config.clone().into(),
        ],
    )).await?;
    ConfigurationRow::seed(&transaction, channel.id).await?;
    let device = &topology[0].0;
    transaction.execute_raw(statement(
        "INSERT INTO device(id,channel_id,device_name,device_type,status,driver_config) VALUES(?,?,?,?,?,?)",
        [device.id.into(), device.channel_id.into(), device.device_name.clone().into(),
         device.device_type.clone().into(), (device.status as i16).into(), device.driver_config.clone().into()],
    )).await?;
    let point = &topology[0].1[0];
    transaction.execute_raw(statement(
        "INSERT INTO point(id,device_id,name,key,type,data_type,access_mode,driver_config) VALUES(?,?,?,?,?,?,?,?)",
        [point.id.into(), point.device_id.into(), point.name.clone().into(), point.key.clone().into(),
         (point.r#type as i16).into(), (point.data_type as i16).into(), (point.access_mode as i16).into(),
         point.driver_config.clone().into()],
    )).await?;
    transaction.commit().await?;
    let activation = auth.repository().channel_activation_store();
    let attempt = activation
        .update(1, 1, ActivationUpdate::Activating)
        .await?;
    let bus = Arc::new(SouthwardDataBus::default());
    let configuration = manager.validate_staged_topology(topology_input(&channel, &topology))?;
    let prepared = manager
        .prepare_channel_activation(configuration, 1, &bus)
        .await?;
    let validated = manager
        .validate_install_batch(vec![prepared])
        .map_err(|rejection| rejection.error)?;
    assert_eq!(
        manager
            .install_channel_activations(validated)
            .map_err(|rejection| rejection.error)?,
        [1]
    );
    manager.start_activated_channel(1, 6000).await?;
    activation
        .update(1, 1, ActivationUpdate::Active(attempt))
        .await?;
    let (mut peer, _) = timeout(Duration::from_secs(5), listener.accept()).await??;

    let result: Result<(OperationId, [u8; 12]), Box<dyn Error>> = async {
        let authority = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
        let engineer = format!("user:{}", principal.user_id);
        let limits = coordinator.capacity();
        let evidence = || ControlVerification {
            principal: engineer.clone(),
            reason: "Verified isolated Modbus route ownership".into(),
            evidence: json!({"artifactSha256":identity.checksum,"unit":1}),
        };
        authorities.create(authority, "isolated Modbus".into(), &engineer, limits, &receiving).await?;
        authorities.verify(authority, 1_i64.try_into()?, evidence(), limits, &receiving).await?;
        let route = authorities.propose_route(ControlRouteProposal {
                authority_id: authority, channel_id: 1.try_into()?, device_id: 10.try_into()?,
                expected_revision: None,
                route_snapshot: json!({"artifactSha256":identity.checksum,"protocol":"modbus","unit":1}),
            },
            &engineer, "Explicit isolated device route", limits, &receiving,
        ).await?;
        authorities.verify_route(10.try_into()?, route.revision, evidence(), limits, &receiving).await?;

        let request = request_input_fixture::input(&original, || (
            ControlRequestControlRequest::PointWrite { point_id: 7.try_into().expect("fixture point"), value: ControlValue::Json(json!(0xD00D)) },
            ControlCaller {
                broker: None,
                user: Some(principal.clone()),
                principal: engineer,
                scope: "control".into(),
                idempotency_key: "core-c-modbus-accepted".parse().expect("fixture key"),
                timeout_ms: Some(8000),
                expected_configuration_revision: Some(1i64.try_into().expect("fixture revision")),
                expected_target: ControlTargetExpectation { channel_id:Some(1.try_into().expect("fixture channel")), device_id:Some(10.try_into().expect("fixture device")) },
                received_at: Instant::now(),
            },
        ))?;
        let operation = control.submit(request).await.into_parts().value?;
        let id = operation.operation_id;
        let packet = read_write(&mut peer, 125, 0xD00D).await?;
        let history_read = Shared::try_new(&original, || DataLease::from(ByteLease::new(original.clone())))?;
        let (pending, events) = auth.repository().control_history().read_snapshot(id, &history_read)
            .await?
            .ok_or("missing durable write")?;
        assert_eq!(pending.state, ControlOperationState::Dispatching);
        assert_eq!(pending.phase, Some(ControlSendPhase::ParameterWrite));
        assert_eq!(events.iter().filter(|event| {
            event.previous_state == Some(ControlOperationState::Registered)
                && event.state == ControlOperationState::Dispatching
                && event.phase == Some(ControlSendPhase::ParameterWrite)
        }).count(), 1);
        drop((pending, events));
        drop(history_read);
        peer.write_all(&packet).await?;
        let read = Shared::try_new(&original, || DataLease::from(ByteLease::new(original.clone())))?;
        timeout(Duration::from_secs(5), async {
            loop {
                let operation = coordinator.get(id, &read).await?.ok_or("missing durable write outcome")?;
                if operation.state == ControlOperationState::ServiceAccepted {
                    return Ok::<_, Box<dyn Error>>(());
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        }).await??;
        // A lifecycle writer takes the ingress fence before updating the
        // channel index. A history reader must never pin that index and wait
        // for the same fence, even while it is adding a live observation.
        let ingress = manager.get_channel(1)
            .map(|entry| Arc::clone(&entry.ingress))
            .ok_or("missing live channel")?;
        let history = repository.control_history_reader();
        let retention = request_input_fixture::input(&original, || ())?.into_parts().retention;
        let executor = Handle::current();
        let (send, receive) = mpsc::sync_channel(1);
        let guard = ingress.session.lock().map_err(|_| "session poisoned")?;
        let (timely, available, complete) = thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let response = executor.block_on(control.details(history.as_ref(), id, &retention));
                let _cancelled = send.send(());
                response.map(|result| result.is_some_and(|details|
                    details.operation.operation_id==id &&
                    details.operation.state==ControlOperationState::ServiceAccepted))
            });
            let timely = receive.recv_timeout(Duration::from_secs(2)).is_ok();
            let available = matches!(manager.runtime.index.channels.try_get_mut(&1), TryResult::Present(_));
            drop(guard);
            (timely, available, reader.join())
        });
        let complete = complete.map_err(|_| "control history reader panicked")??;
        if !(timely && available && complete) {
            return Err("history must complete without retaining a channel index guard behind the sample fence".into());
        }
        Ok((id, packet))
    }.await;
    coordinator.shutdown().await?;
    manager
        .shutdown(TimeInstant::now() + Duration::from_secs(6))
        .await?;
    northward
        .shutdown(TimeInstant::now() + Duration::from_secs(2))
        .await?;
    auth.service.stop().await?;
    assert_eq!(
        timeout(Duration::from_secs(3), peer.read(&mut [0_u8; 1])).await??,
        0
    );
    let (id, packet) = result?;
    println!("OBSERVED_CORE_MODBUS_WRITE_FRAME\t{packet:02x?}");
    println!("OBSERVED_CORE_MODBUS_CONTROL_C_ABI\t{}\t{id}\tauthenticated-http-input\tdurable-grant-before-write\tunit-1-function-6-address-125\texact-echo-service-accepted\tjoined-eof",identity.checksum);
    Ok(())
}
