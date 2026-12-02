//! Real native conversion/preparation/session factory for coordinator source-publication tests.

use super::service::EngineeringService;
use crate::{
    collector::NGCollector,
    configuration::{
        ChannelOperationGates, ConfigurationCoordinator, ConfigurationCoordinatorParams,
    },
    southward::{bus::SouthwardDataBus, NGSouthwardManager},
};
use ng_driver_iec61850::{converter::Iec61850Converter, dispatch::IecConnector};
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_domain::{
    domain::control::ControlCapacity,
    settings::{Collector, ControlSettings, EngineeringSettings, Southward},
};
use ng_gateway_models::sample::Freshness;
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_sdk::{
    capability::Definition,
    engineering::Originals,
    error::DriverResult,
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel, SouthwardInitContext},
        preparation::{Context, Resources},
        supervised::SupervisedDriver,
        Driver, DriverFactory, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::{
        converter::SouthwardModelConverter,
        observer::SouthwardObserverLabels,
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
        state::Phase,
    },
};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use std::{error::Error, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

/// This adapter uses real native behavior; artifact identity is tested separately by the dynamic cohort.
struct Factory;
#[async_trait::async_trait]
impl DriverFactory for Factory {
    fn capabilities(&self) -> &'static [Definition] {
        IecConnector::driver_capabilities()
    }
    fn preparation_bytes(&self, channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        IecConnector::preparation_bytes(channel)
    }
    async fn prepare_configuration(
        &self,
        context: Context,
    ) -> DriverResult<Option<Arc<dyn Resources>>> {
        IecConnector::prepare_configuration(context).await
    }
    async fn create_driver(
        &self,
        context: SouthwardInitContext,
    ) -> DriverResult<ng_gateway_sdk::allocation::Shared<dyn Driver>> {
        let output_storage =
            ng_gateway_sdk::allocation::PreparedShared::try_new(&context.allocation_budget)
                .map_err(|error| {
                    ng_gateway_sdk::error::DriverError::ExecutionError(format!(
                        "fixture driver output admission refused: {error}"
                    ))
                })?;

        let observer = context
            .observer_factory
            .create_southward(SouthwardObserverLabels {
                channel_id: context.channel_id,
                driver_kind: Arc::from("iec61850"),
            });
        let ingress = Arc::clone(&context.ingress);
        let retry_policy = context.runtime_channel.connection_policy().backoff;
        let connector = IecConnector::new(context).await?;
        let (supervisor, _) = SupervisorLoop::new(
            connector,
            SupervisorParams {
                retry_policy,
                ..SupervisorParams::default()
            },
            observer,
            Some(ingress),
        );
        Ok(output_storage
            .initialize(SupervisedDriver::new(supervisor))
            .map_err(|error| {
                ng_gateway_sdk::error::DriverError::ExecutionError(format!(
                    "driver output initialization failed: {error}"
                ))
            })?
            .map(|value| value as &dyn ng_gateway_sdk::southward::Driver))
    }
    fn convert_runtime_channel(
        &self,
        model: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        Iec61850Converter.convert_runtime_channel(model)
    }
    fn convert_runtime_device(&self, model: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Iec61850Converter.convert_runtime_device(model)
    }
    fn convert_runtime_point(&self, model: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        Iec61850Converter.convert_runtime_point(model)
    }
    fn convert_runtime_action(&self, model: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        Iec61850Converter.convert_runtime_action(model)
    }
}

/// Fresh auth database already owns the boot schema; install exact in-process native test behavior.
pub(super) struct Fixture {
    /// Sole desired/applied and SQL publication owner.
    pub coordinator: Arc<ConfigurationCoordinator>,
    /// Real host ingress/snapshot and native resource owner.
    pub manager: Arc<NGSouthwardManager>,
}

pub(super) async fn coordinator(
    repository: &SqliteRepository,
    db: &DatabaseConnection,
    engineering: Arc<EngineeringService>,
) -> Result<Fixture, Box<dyn Error>> {
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'native IEC fixture','iec61850',0,'0.0.0-boot',?,?,2,1,1,'/fixture/iec61850',?,'{}')",
        vec![ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),ng_gateway_sdk::sdk::SDK_VERSION.into(),"b".repeat(64).into()])).await?;
    Fixture::attach(repository, engineering).await
}

impl Fixture {
    /// Match the application shutdown boundary: stop configuration jobs, then join actual channel sessions.
    pub(super) async fn shutdown(&self) -> Result<(), Box<dyn Error>> {
        self.coordinator.shutdown().await?;
        self.manager
            .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
            .await?;
        Ok(())
    }
    /// Verify readiness, independent packets, TAL expiry and retained sample identity in this installed channel.
    pub(super) async fn observe_publisher(
        &self,
        channel_id: i32,
        peer: &str,
        interface: &str,
    ) -> Result<(), Box<dyn Error>> {
        let opening = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let phase = self
                    .manager
                    .runtime
                    .index
                    .channels
                    .get(&channel_id)
                    .map(|entry| entry.driver.subscribe_connection_state().borrow().phase);
                if phase == Some(Phase::Initializing) {
                    break;
                }
                if phase == Some(Phase::Failed) {
                    return Err("installed GOOSE source failed before initialization");
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok::<_, &'static str>(())
        })
        .await;
        match opening {
            Ok(result) => result?,
            Err(cause) => {
                let state = self
                    .manager
                    .runtime
                    .index
                    .channels
                    .get(&channel_id)
                    .map(|entry| {
                        (
                            entry.state.clone(),
                            entry.driver.subscribe_connection_state().borrow().clone(),
                        )
                    });
                return Err(format!(
                    "GOOSE publication capture readiness expired: {cause}; actual state={state:?}"
                )
                .into());
            }
        }
        let mut publisher = tokio::process::Command::new(peer)
            .arg(interface)
            .kill_on_drop(true)
            .spawn()?;
        let received = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let devices = self.manager.channel_device_ids(channel_id);
                if devices
                    .first()
                    .and_then(|device| self.manager.get_device_snapshot(*device))
                    .is_some_and(|snapshot| {
                        snapshot
                            .telemetry
                            .values()
                            .any(|entry| entry.sample.freshness == Freshness::Current)
                    })
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let sent = publisher.wait().await?;
        received.map_err(|cause| {
            format!(
                "GOOSE publication Current expired: {cause}; actual devices={:?}",
                self.manager.channel_device_ids(channel_id)
            )
        })?;
        if !sent.success() {
            return Err("independent GOOSE publisher failed".into());
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let devices = self.manager.channel_device_ids(channel_id);
                if devices
                    .first()
                    .and_then(|device| self.manager.get_device_snapshot(*device))
                    .is_some_and(|snapshot| {
                        !snapshot.telemetry.is_empty()
                            && snapshot
                                .telemetry
                                .values()
                                .all(|entry| entry.sample.freshness == Freshness::Stale)
                    })
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    }

    /// Recreate fresh runtime owners from the same durable source/driver catalog after confirmed stop.
    pub(super) async fn attach(
        repository: &SqliteRepository,
        engineering: Arc<EngineeringService>,
    ) -> Result<Self, Box<dyn Error>> {
        let allocation_budget =
            ng_gateway_runtime::admission::ByteBudget::try_new(256 * 1024 * 1024)?;
        let receiving =
            ng_gateway_runtime::allocation::Shared::try_new(&allocation_budget, || {
                ng_gateway_runtime::admission::DataLease::from(
                    ng_gateway_runtime::admission::ByteLease::new(allocation_budget.clone()),
                )
            })?;
        let installed = repository
            .driver_artifacts()
            .driver_installation(1, &receiving)
            .await?
            .ok_or("native fixture driver")?;
        let identity = (*installed.identity).clone();
        let registry = Arc::new(dashmap::DashMap::new());
        registry.insert(
            1,
            crate::southward::loader::SouthwardRegistration::fixture(
                ng_gateway_runtime::allocation::Shared::try_new(&allocation_budget, || Factory)
                    .map_err(|error| {
                        ng_gateway_domain::error::NGError::Error(format!(
                            "fixture factory admission refused: {error}"
                        ))
                    })?
                    .map(|value| value as &dyn ng_gateway_sdk::southward::DriverFactory),
                identity,
            ),
        );
        let metrics = Arc::new(NGMetricsHub::new()?);
        let settings = Arc::new(Southward::default());
        let runtime = Arc::new(NGSouthwardManager::new(
            registry,
            Arc::clone(&metrics),
            Arc::clone(&settings),
            Arc::new(ng_gateway_sdk::revocation::Unavailable),
            Arc::clone(&engineering) as Arc<dyn Originals>,
            allocation_budget.clone(),
            tokio::runtime::Handle::current(),
        )?);
        let collector = Arc::new(NGCollector::new(
            Collector::default(),
            Arc::clone(&runtime),
            metrics,
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        ));
        let manager = Arc::clone(&runtime);
        let coordinator = ConfigurationCoordinator::new(ConfigurationCoordinatorParams {
            activation_store: repository.channel_activation_store(),
            restoration: repository.channel_restoration(),
            writer: repository.configuration_writer(),
            publication_store: repository.publication_writer(),
            runtime,
            collector,
            capabilities: None,
            bus: Arc::new(SouthwardDataBus::default()),
            gates: Arc::new(ChannelOperationGates::default()),
            settings,
            engineering: Some(engineering),
            publication_limits: (&EngineeringSettings::default()).into(),
            control_capacity: ControlCapacity::from(&ControlSettings::default()),
            host_runtime: tokio::runtime::Handle::current(),
            original: allocation_budget.clone(),
        })?;
        Ok(Self {
            coordinator,
            manager,
        })
    }
}
