//! One factory discriminates complete MMS and Ethernet acquisition lifecycles.

use crate::{
    commissioning::Association, config::config_error, connector::MmsConnector, handle::MmsHandle,
    model::MmsChannel, query, session::MmsSession,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::{
    goose::connector::{GooseConnector, GooseSession, Handle as GooseHandle},
    model::GooseChannel,
};
use bytes::Bytes;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::binding::{ControlBinding, PhysicalAuthorityId},
    value::NGValue,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    capability::{Context as CapabilityContext, Definition, Reply},
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{
        commissioning::{
            Context as CommissioningContext, Features, IsolatedTarget, ObservationScope,
            Session as CommissioningSession,
        },
        concurrency::CollectorConcurrencyProfile,
        model::SouthwardInitContext,
        preparation::{Context, Resources},
        supervised::SouthwardHandle,
        CollectItem, CollectionGroupKey, RuntimeAction, RuntimeChannel, RuntimeDevice,
        RuntimeParameter, RuntimePoint,
    },
    supervision::{
        protocol::{Connector, RunOutcome, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use std::sync::Arc;

/// A protocol adapter boundary; runtime models never carry the other protocol's fields.
pub enum IecConnector {
    Mms(MmsConnector),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Goose(Box<GooseConnector>),
}
/// Protocol-specific data-plane handle published only after actual complete readiness.
pub enum Handle {
    Mms(Arc<MmsHandle>),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Goose(Arc<GooseHandle>),
}

#[async_trait::async_trait]
impl SouthwardHandle for Handle {
    fn prepare_observation(
        &self,
        scope: ObservationScope,
    ) -> DriverResult<Arc<dyn CommissioningSession>> {
        match self {
            Self::Mms(handle) => handle.prepare_observation(scope),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(handle) => handle.prepare_observation(scope),
        }
    }
    fn resolve_control_binding(
        &self,
        authority: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        match self {
            Self::Mms(handle) => handle.resolve_control_binding(authority, request),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(handle) => handle.resolve_control_binding(authority, request),
        }
    }
    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        match self {
            Self::Mms(handle) => handle.collection_group_key(device),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(handle) => handle.collection_group_key(device),
        }
    }
    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        match self {
            Self::Mms(handle) => handle.collector_concurrency_profile(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(handle) => handle.collector_concurrency_profile(),
        }
    }
    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        match self {
            Self::Mms(handle) => handle.session_capabilities(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(handle) => handle.session_capabilities(),
        }
    }
    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        match self {
            Self::Mms(handle) => handle.compile_collection_plan(items, expected, plan_key, budget),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(handle) => {
                handle.compile_collection_plan(items, expected, plan_key, budget)
            }
        }
    }
    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        match self {
            Self::Mms(handle) => handle.execute_compiled_plan(plan, context).await,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(handle) => handle.execute_compiled_plan(plan, context).await,
        }
    }
    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        match self {
            Self::Mms(handle) => {
                handle
                    .execute_action(device, action, parameters, context)
                    .await
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(handle) => {
                handle
                    .execute_action(device, action, parameters, context)
                    .await
            }
        }
    }
    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        match self {
            Self::Mms(handle) => handle.write_point(device, point, value, context).await,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(handle) => handle.write_point(device, point, value, context).await,
        }
    }
}

pub(crate) enum Connection {
    Mms(Box<MmsSession>),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Goose(Box<GooseSession>),
}
/// One retained protocol-specific physical connection and its supervised handle.
pub struct IecSession {
    connection: Connection,
    handle: Arc<Handle>,
}
#[async_trait::async_trait]
impl Session for IecSession {
    type Handle = Handle;
    type Error = DriverError;
    fn handle(&self) -> &Arc<Handle> {
        &self.handle
    }
    async fn init(&mut self, context: &SessionContext) -> DriverResult<()> {
        match &mut self.connection {
            Connection::Mms(session) => session.init(context).await,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Connection::Goose(session) => session.init(context).await,
        }
    }
    async fn run(&mut self, context: SessionContext) -> DriverResult<RunOutcome> {
        match &mut self.connection {
            Connection::Mms(session) => session.run(context).await,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Connection::Goose(session) => session.run(context).await,
        }
    }
    async fn shutdown(&mut self) -> DriverResult<()> {
        match &mut self.connection {
            Connection::Mms(session) => session.shutdown().await,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Connection::Goose(session) => session.shutdown().await,
        }
    }
}

#[async_trait::async_trait]
impl Connector for IecConnector {
    type InitContext = SouthwardInitContext;
    type Handle = Handle;
    type Session = IecSession;
    fn preparation_bytes(channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        if channel.downcast_ref::<MmsChannel>().is_some() {
            return MmsConnector::preparation_bytes(channel);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if channel.downcast_ref::<GooseChannel>().is_some() {
            return GooseConnector::preparation_bytes(channel);
        }
        Err(config_error("foreign IEC 61850 protocol channel"))
    }
    async fn prepare_configuration(context: Context) -> DriverResult<Option<Arc<dyn Resources>>> {
        if context.channel.downcast_ref::<MmsChannel>().is_some() {
            return MmsConnector::prepare_configuration(context).await;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if context.channel.downcast_ref::<GooseChannel>().is_some() {
            return GooseConnector::prepare_configuration(context).await;
        }
        Err(config_error("foreign IEC 61850 protocol channel"))
    }
    async fn new(context: SouthwardInitContext) -> DriverResult<Self> {
        if context
            .runtime_channel
            .downcast_ref::<MmsChannel>()
            .is_some()
        {
            return MmsConnector::new(context).await.map(Self::Mms);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if context
            .runtime_channel
            .downcast_ref::<GooseChannel>()
            .is_some()
        {
            return GooseConnector::new(context)
                .await
                .map(|connector| Self::Goose(Box::new(connector)));
        }
        Err(config_error("foreign IEC 61850 protocol channel"))
    }
    async fn connect(&self, context: SessionContext) -> DriverResult<IecSession> {
        match self {
            Self::Mms(connector) => {
                let session = connector.connect(context).await?;
                let handle = Arc::new(Handle::Mms(Arc::clone(session.handle())));
                Ok(IecSession {
                    connection: Connection::Mms(Box::new(session)),
                    handle,
                })
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(connector) => {
                let session = connector.connect(context).await?;
                let handle = Arc::new(Handle::Goose(Arc::clone(session.handle())));
                Ok(IecSession {
                    connection: Connection::Goose(Box::new(session)),
                    handle,
                })
            }
        }
    }
    fn commissioning_features() -> Features {
        Features::OBSERVE
            .with(Features::CONNECT)
            .with(Features::SERVICES)
            .with(Features::MMS)
    }
    fn prepare_isolated(
        target: IsolatedTarget,
        context: &CommissioningContext,
    ) -> DriverResult<Arc<dyn CommissioningSession>> {
        Association::prepare(target, context)
    }
    fn driver_capabilities() -> &'static [Definition] {
        query::DEFINITIONS
    }
    fn collector_concurrency_profile_hint(&self) -> CollectorConcurrencyProfile {
        match self {
            Self::Mms(connector) => connector.collector_concurrency_profile_hint(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(connector) => connector.collector_concurrency_profile_hint(),
        }
    }
    async fn invoke_driver_capability(
        &self,
        id: &str,
        payload: Bytes,
        context: CapabilityContext,
    ) -> DriverResult<Reply> {
        match self {
            Self::Mms(connector) => {
                connector
                    .invoke_driver_capability(id, payload, context)
                    .await
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(_) => Err(DriverError::CapabilityNotSupported {
                capability_id: id.into(),
            }),
        }
    }
    fn classify_error(&self, phase: FailurePhase, error: &DriverError) -> FailureKind {
        match self {
            Self::Mms(connector) => connector.classify_error(phase, error),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(connector) => connector.classify_error(phase, error),
        }
    }
    async fn shutdown(&self) -> DriverResult<()> {
        match self {
            Self::Mms(connector) => connector.shutdown().await,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Goose(connector) => connector.shutdown().await,
        }
    }
}
