#[cfg(feature = "generated-address-space")]
use std::time::Duration;
use std::{
    sync::{Arc, OnceLock},
    time::Instant,
};

use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::sync::Mutex;
use opcua_types::{
    admission::{cloning::AdmittedClone, shared::SharedDecoded, DecodeScope, Decoded},
    extension_object::ExtensionObject,
    AttributeId, BuildInfo, DataValue, DateTime, EncodingResult, Error, LocalizedText, ServerState,
    ServerStatusDataType, StatusCode, VariableId, Variant,
};
#[cfg(feature = "generated-address-space")]
use opcua_types::{MonitoringMode, NodeId};

use crate::{node_manager::SyncSampler, SubscriptionCache};

/// Server status authority and its periodic publication lifecycle.
pub struct ServerStatusWrapper {
    pub(crate) source: SharedDecoded<StatusSource>,
    subscriptions: Arc<SubscriptionCache>,
    sampler: SyncSampler,
}

/// Actual immutable source ownership shared by periodic samplers without retaining their registry.
pub(crate) struct StatusSource {
    status: Mutex<ServerStatusDataType>,
    shutdown: OnceLock<ShutdownTarget>,
    budget: ByteBudget,
}

struct ShutdownTarget {
    reason: Decoded<LocalizedText>,
    deadline: Instant,
    time: DateTime,
}

impl ShutdownTarget {
    fn seconds_remaining(&self) -> EncodingResult<u32> {
        let seconds = self
            .deadline
            .saturating_duration_since(Instant::now())
            .as_secs();
        u32::try_from(seconds).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfRange,
                "Shutdown interval exceeds the advertised UInt32 domain",
            )
        })
    }
}

impl StatusSource {
    /// Construct the real typed source snapshot after admitting every new allocation.
    pub(crate) fn sample(&self, id: VariableId) -> EncodingResult<Option<Decoded<DataValue>>> {
        let now = DateTime::now();
        let scope = DecodeScope::new(&self.budget);
        let (value, source_time) = match id {
            VariableId::ServerServerStatus => {
                let body = ExtensionObject::build(DecodeScope::new(&self.budget), |body_scope| {
                    let mut snapshot = self.status.lock().try_clone(body_scope)?;
                    snapshot.current_time = now;
                    if let Some(shutdown) = self.shutdown.get() {
                        snapshot.seconds_till_shutdown = shutdown.seconds_remaining()?;
                        snapshot.shutdown_reason =
                            shutdown.reason.as_ref().try_clone(body_scope)?;
                    }
                    Ok(snapshot)
                })?;
                (Variant::ExtensionObject(body), now)
            }
            VariableId::ServerServerStatusCurrentTime => {
                scope.reserve_array::<DateTime>(1)?;
                (Variant::DateTime(Box::new(now)), now)
            }
            VariableId::ServerServerStatusSecondsTillShutdown => {
                let Some(shutdown) = self.shutdown.get() else {
                    return Ok(None);
                };
                (Variant::UInt32(shutdown.seconds_remaining()?), now)
            }
            VariableId::ServerServerStatusShutdownReason => {
                let Some(shutdown) = self.shutdown.get() else {
                    return Ok(None);
                };
                scope.reserve_array::<LocalizedText>(1)?;
                let reason = shutdown.reason.as_ref().try_clone(&scope)?;
                (Variant::LocalizedText(Box::new(reason)), shutdown.time)
            }
            _ => return Ok(None),
        };
        Ok(Some(scope.finish(DataValue {
            value: Some(value),
            status: Some(StatusCode::Good),
            source_timestamp: Some(source_time),
            server_timestamp: Some(now),
            ..Default::default()
        })))
    }
}

impl ServerStatusWrapper {
    pub(crate) fn new(
        build_info: &BuildInfo,
        subscriptions: Arc<SubscriptionCache>,
        budget: &ByteBudget,
    ) -> EncodingResult<Self> {
        let source = SharedDecoded::build(DecodeScope::new(budget), |scope| {
            Ok(StatusSource {
                status: Mutex::new(ServerStatusDataType {
                    start_time: DateTime::null(),
                    current_time: DateTime::now(),
                    state: ServerState::Shutdown,
                    build_info: build_info.try_clone(scope)?,
                    seconds_till_shutdown: 0,
                    shutdown_reason: LocalizedText::null(),
                }),
                shutdown: OnceLock::new(),
                budget: budget.clone(),
            })
        })?;
        let sampler = SyncSampler::new(budget)?;
        Ok(Self {
            source,
            subscriptions,
            sampler,
        })
    }

    #[cfg(feature = "generated-address-space")]
    pub(crate) fn get_managed_id(&self, id: &NodeId) -> Option<VariableId> {
        let id = id.as_variable_id().ok()?;
        matches!(
            id,
            VariableId::ServerServerStatus
                | VariableId::ServerServerStatusCurrentTime
                | VariableId::ServerServerStatusSecondsTillShutdown
                | VariableId::ServerServerStatusShutdownReason
        )
        .then_some(id)
    }

    #[cfg(feature = "generated-address-space")]
    pub(crate) fn subscribe_to_component(
        &self,
        id: VariableId,
        mode: MonitoringMode,
        handle: crate::MonitoredItemHandle,
        sampling_interval: Duration,
    ) -> EncodingResult<()> {
        let source = self.source.clone();
        self.sampler.add_sampler(
            &id.into(),
            AttributeId::Value,
            move || match source.sample(id) {
                Ok(value) => value,
                Err(error) => Some(DecodeScope::new(&source.budget).finish(DataValue {
                    status: Some(error.status()),
                    server_timestamp: Some(DateTime::now()),
                    ..Default::default()
                })),
            },
            mode,
            handle,
            sampling_interval,
        )
    }

    pub(crate) fn sampler(&self) -> &SyncSampler {
        &self.sampler
    }

    fn notify_status_object_change(&self) -> EncodingResult<()> {
        self.subscriptions
            .maybe_notify_source(
                [(&VariableId::ServerServerStatus.into(), AttributeId::Value)].into_iter(),
                |_, _, _| self.source.sample(VariableId::ServerServerStatus),
            )
            .map_err(|status| {
                Error::new(status, "Cannot notify the current admitted server status")
            })
    }

    /// Change the authoritative advertised state, then report any notification admission failure.
    pub fn set_state(&self, state: ServerState) -> EncodingResult<()> {
        self.source.status.lock().state = state;
        let value = DecodeScope::new(self.source.allocation_budget())
            .finish(DataValue::new_now(state as i32));
        self.subscriptions
            .notify_data_change(
                [(
                    value,
                    &VariableId::ServerServerStatusState.into(),
                    AttributeId::Value,
                )]
                .into_iter(),
            )?
            .ensure_success()?;
        self.notify_status_object_change()
    }

    pub(crate) fn set_server_started(&self) -> EncodingResult<()> {
        self.source.status.lock().start_time = DateTime::now();
        self.set_state(ServerState::Running)
    }

    pub(crate) fn schedule_shutdown(
        &self,
        reason: &LocalizedText,
        deadline: Instant,
    ) -> EncodingResult<()> {
        if deadline.saturating_duration_since(Instant::now()).as_secs() > u64::from(u32::MAX) {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "Shutdown interval exceeds UInt32 seconds",
            ));
        }
        let reason = Decoded::cloned(reason, DecodeScope::new(self.source.allocation_budget()))?;
        self.source
            .shutdown
            .set(ShutdownTarget {
                reason,
                deadline,
                time: DateTime::now(),
            })
            .map_err(|_| {
                Error::new(
                    StatusCode::BadInvalidState,
                    "Server shutdown is already scheduled",
                )
            })
    }

    /// Read build metadata under the actual source lock; borrowed fields cannot escape its guard.
    pub fn build_info<T>(&self, read: impl FnOnce(&BuildInfo) -> T) -> T {
        read(&self.source.status.lock().build_info)
    }

    /// Read the current authoritative advertised state.
    pub fn state(&self) -> ServerState {
        self.source.status.lock().state
    }

    /// Read the actual startup time recorded before Running is published.
    pub fn start_time(&self) -> DateTime {
        self.source.status.lock().start_time
    }

    /// Read a bounded countdown from the original scheduled deadline.
    pub fn seconds_till_shutdown(&self) -> EncodingResult<Option<u32>> {
        self.source
            .shutdown
            .get()
            .map(ShutdownTarget::seconds_remaining)
            .transpose()
    }

    /// Copy the stored shutdown reason after admitting its actual new text backing.
    pub fn shutdown_reason(&self, scope: &DecodeScope) -> EncodingResult<Option<LocalizedText>> {
        self.source
            .shutdown
            .get()
            .map(|target| target.reason.as_ref().try_clone(scope))
            .transpose()
    }
}
