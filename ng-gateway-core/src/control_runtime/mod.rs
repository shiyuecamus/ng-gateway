//! Resolve authenticated intent against one runtime generation before durable dispatch.

use ng_gateway_models::{
    broker::Refusal,
    control::{
        binding::{ControlFootprint, PhysicalAuthorityId},
        method::{ActionTarget, MethodInput},
    },
    identity::{
        AuthorityRevision, BindingRevision, ConfigurationRevision, DeviceId, OperationId, PointId,
    },
    value::{range::TypedRange, NGValue},
};
mod resolution;
use resolution::{method_arguments, ActionStorage, PointBacking, PointLogical};

use crate::{
    control::{
        admission::ControlAdmission, ControlCoordinator, ControlExecution, ControlLaunch,
        ControlUserAuthorization,
    },
    native_operation::ComponentBackend,
    northward::{actor::AppActor, manager::NGNorthwardManager},
    southward::{
        index::ActionLookup,
        native_driver::{driver_failure, RuntimeDriver},
        NGSouthwardManager,
    },
};

use chrono::{Duration as ChronoDuration, Utc};
use ng_gateway_common::metrics::control::ControlResult;
use ng_gateway_domain::{
    authentication::{
        AuthenticatedPrincipal, AuthenticationAuthority, ControlRegistrationSession, Permission,
    },
    domain::{
        control::{
            access::Grant,
            intent::{OriginalIntent, Structure},
            target::{Parameter, Resolution, ResolvedControlTarget},
            ControlAuthority, ControlCapacity, ControlOperation, ControlRegistration,
            ControlRouteBinding, ControlRouteProposal, ControlVerification,
            ControlVerificationState,
        },
        control_request::{
            CancelControlRequest, ControlCaller, ControlOperationDetails, ControlRequest,
            ControlTargetExpectation, ControlValue, CreateControlAuthority, ProposeControlRoute,
            ReconcileControlRequest, VerifyControlAuthority,
        },
    },
    enums::common::{EntityType, Operation},
    error::{auth::AuthError, NGError, NGResult},
    ports::{
        control_binding::ControlAuthorityStore,
        control_history::{ControlHistoryReader, ControlHistorySnapshot},
        driver_registration::{DriverArtifactReader, DriverInstallation},
    },
    rbac,
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_error::control::WritePointErrorKind;
use ng_gateway_native::{
    budget::HostBudgetProvider, control_progress::HostControlContext, factory::FactoryError,
    operation::NativeOperation, southward_control::ControlAuthority as NativeControlAuthority,
};

use ng_gateway_repository::{
    action::read::{ReadError as ActionReadError, SqliteActionReader},
    channel_configuration::read::{
        ReadError as ActivationReadError, SqliteChannelActivationReader,
    },
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::{
    admission::{ByteLease as AdmissionByteLease, DataLease as AdmissionDataLease},
    allocation::Shared as AllocationShared,
    control::{ControlBindingRequest, ControlContext, ControlOutcome, ControlTarget},
    error::{DriverError, DriverResult},
    ingress::{scalar::JsonScalar, SampleIngress},
    southward::{
        codec::ValueCodec,
        types::AccessMode,
        validation::{ActionInputLimits, ActionInputs, ResolvedActionInputs},
        RuntimeAction, RuntimeDevice, RuntimePoint,
    },
};
use serde::Serialize;
use std::{
    alloc::Layout,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::time::{timeout_at, Instant as TokioInstant};
use uuid::Uuid;

/// Control resolution and runtime fencing, shared by HTTP and authenticated northward ingress.
pub(crate) struct ControlRuntime {
    authentication: Arc<dyn AuthenticationAuthority>,
    pub(crate) coordinator: Arc<ControlCoordinator>,
    authorities: Arc<dyn ControlAuthorityStore>,
    driver_artifacts: Arc<dyn DriverArtifactReader>,
    actions: Arc<SqliteActionReader>,
    activation: SqliteChannelActivationReader,
    southward: Arc<NGSouthwardManager>,
    northward: Arc<NGNorthwardManager>,
}

/// The installed capabilities used by control resolution, with transaction ownership in storage.
pub(crate) struct ControlPersistence {
    /// Installed authority mutations and route reads.
    pub authorities: Arc<dyn ControlAuthorityStore>,
    /// Artifact identities used to verify the live route target.
    pub driver_artifacts: Arc<dyn DriverArtifactReader>,
    /// Stored action bindings.
    pub actions: Arc<SqliteActionReader>,
    /// Effective channel revisions and activation state.
    pub activation: SqliteChannelActivationReader,
}

/// The existing source identity and any HTTP storage transfer cross resolution together.
struct ControlIngress {
    /// Native application authority stays bound to the producing actor.
    source: Option<Arc<AppActor>>,
    /// Original ingress storage survives native completion without replacing the control token.
    input_credit: Shared<DataLease>,
}

/// Immutable resolved inputs. No driver may resolve a different configured target later.
enum Invocation {
    Method {
        action: Arc<dyn RuntimeAction>,
        arguments: Vec<MethodInput>,
    },
    Point {
        point: Arc<dyn RuntimePoint>,
        value: NGValue,
        backing: PointBacking,
    },
    Action {
        action: Arc<dyn RuntimeAction>,
        parameters: ResolvedActionInputs<ByteLease>,
    },
}

impl Invocation {
    fn binding_request<'a>(&'a self, device: &'a dyn RuntimeDevice) -> ControlBindingRequest<'a> {
        match self {
            Self::Point { point, value, .. } => ControlBindingRequest::Point {
                device,
                point: point.as_ref(),
                value,
            },
            Self::Method { action, arguments } => ControlBindingRequest::Method {
                device,
                action: action.as_ref(),
                arguments,
            },
            Self::Action { action, parameters } => ControlBindingRequest::Action {
                device,
                action: action.as_ref(),
                parameters,
            },
        }
    }

    async fn execute(
        self,
        driver: RuntimeDriver,
        device: Arc<dyn RuntimeDevice>,
        context: HostControlContext,
        limits: ControlCapacity,
    ) -> DriverResult<ControlOutcome> {
        match self {
            Self::Point {
                point,
                value,
                backing,
            } => {
                backing.transfer(context.receiving())?;
                match driver.backend() {
                    ComponentBackend::Native(driver) => {
                        let request = driver.control_request(
                            ControlBindingRequest::Point {
                                device: device.as_ref(),
                                point: point.as_ref(),
                                value: &value,
                            },
                            context.receiving(),
                        )?;
                        NativeOperation::execute_southward_control(
                            &driver.object,
                            driver.key()?,
                            &request.view(),
                            context,
                            limits,
                        )
                        .await
                    }
                    ComponentBackend::Fixture(driver) => {
                        driver
                            .write_point(device, point, &value, linked_context(context)?)
                            .await
                    }
                }
            }
            Self::Method { action, arguments } => match driver.backend() {
                ComponentBackend::Native(driver) => {
                    let request = driver.control_request(
                        ControlBindingRequest::Method {
                            device: device.as_ref(),
                            action: action.as_ref(),
                            arguments: &arguments,
                        },
                        context.receiving(),
                    )?;
                    NativeOperation::execute_southward_control(
                        &driver.object,
                        driver.key()?,
                        &request.view(),
                        context,
                        limits,
                    )
                    .await
                }
                ComponentBackend::Fixture(driver) => {
                    driver
                        .invoke_method(device, action, arguments, linked_context(context)?)
                        .await
                }
            },
            Self::Action { action, parameters } => {
                let parameters = parameters.transfer(&ActionStorage(context.receiving()))?;
                match driver.backend() {
                    ComponentBackend::Native(driver) => {
                        let request = driver.control_request(
                            ControlBindingRequest::Action {
                                device: device.as_ref(),
                                action: action.as_ref(),
                                parameters: &parameters,
                            },
                            context.receiving(),
                        )?;
                        NativeOperation::execute_southward_control(
                            &driver.object,
                            driver.key()?,
                            &request.view(),
                            context,
                            limits,
                        )
                        .await
                    }
                    ComponentBackend::Fixture(driver) => {
                        driver
                            .execute_action(device, action, parameters, linked_context(context)?)
                            .await
                    }
                }
            }
        }
    }
}

fn linked_context(context: HostControlContext) -> DriverResult<ControlContext> {
    context.try_map_receiving(|original| {
        let budget = HostBudgetProvider::retained_sdk(original.budget())
            .map_err(|_| DriverError::DataAdmission)?;
        AllocationShared::try_new(&budget, || {
            (
                AdmissionDataLease::from(AdmissionByteLease::new(budget.clone())),
                original,
            )
        })
        .map(|owner| owner.map(|owned| &owned.0))
        .map_err(|_| DriverError::DataAdmission)
    })
}

impl ControlRuntime {
    /// Only the original human operator can request cancellation on its retained owner.
    pub(crate) async fn cancel_operation(
        &self,
        id: OperationId,
        request: RequestInput<CancelControlRequest>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlOperation>> {
        if !request
            .origin()
            .allocation_budget()
            .is_same_domain(&self.coordinator.original)
            || request.check().is_err()
        {
            return request.map(|_| Err(NGError::ServiceUnavailable));
        }
        let checked = async {
            request.validate()?;
            let admission = self.coordinator.admit_preflight(request.storage_credit())?;
            let requested = self
                .coordinator
                .cancellation_requested(id, principal.user_id, request.storage_credit())
                .await?;
            let decision = self
                .authentication
                .authorize(
                    principal.user_id,
                    principal.credential_generation,
                    &Permission::operation(
                        EntityType::Point,
                        Operation::WritePoint,
                        "point:execute",
                    ),
                )
                .await?;
            if !self.authentication.control_ready() || !decision.allowed {
                return Err(AuthError::Forbidden.into());
            }
            admission.release();
            Ok::<_, NGError>((decision.policy_revision, requested))
        }
        .await;
        match checked {
            Ok((revision, requested)) => {
                self.coordinator
                    .request_cancellation(requested, request, principal, revision)
                    .await
            }
            Err(error) => request.map(|_| Err(error)),
        }
    }
    pub(crate) fn new(
        authentication: Arc<dyn AuthenticationAuthority>,
        coordinator: Arc<ControlCoordinator>,
        persistence: ControlPersistence,
        southward: Arc<NGSouthwardManager>,
        northward: Arc<NGNorthwardManager>,
    ) -> Arc<Self> {
        Arc::new(Self {
            authentication,
            coordinator,
            authorities: persistence.authorities,
            driver_artifacts: persistence.driver_artifacts,
            actions: persistence.actions,
            activation: persistence.activation,
            southward,
            northward,
        })
    }

    /// HTTP data transfers into the retained invocation; its business token keeps its own deadline.
    pub(crate) async fn submit(
        &self,
        input: RequestInput<(ControlRequest, ControlCaller)>,
    ) -> RequestInput<NGResult<ControlOperation>> {
        if !input
            .origin()
            .allocation_budget()
            .is_same_domain(&self.coordinator.original)
            || input.check().is_err()
        {
            return input.map(|_| Err(NGError::ServiceUnavailable));
        }
        let received_at = input.origin().received_at();
        let credit = input.storage_credit().clone();
        input
            .then(|(request, mut caller)| async move {
                caller.received_at = caller.received_at.min(received_at);
                self.submit_resolved(request, caller, None, credit).await
            })
            .await
    }

    /// Native results retain their original receipt until the concrete producer hands them off.
    pub(crate) async fn submit_from_app(
        &self,
        request: ControlRequest,
        caller: ControlCaller,
        source: Arc<AppActor>,
        receiving: Shared<DataLease>,
    ) -> BackingOwner<NGResult<ControlOperation>, Shared<DataLease>> {
        let result = if receiving.is_admitted_by(&self.coordinator.original) {
            self.submit_resolved(request, caller, Some(source), receiving.clone())
                .await
        } else {
            Err(NGError::DataAdmission)
        };
        BackingOwner::new(result, receiving)
    }

    /// Re-evaluate the authenticated operator inside the actual accepted mutation worker.
    async fn administer<T, U, Make, Work>(
        &self,
        input: RequestInput<T>,
        principal: AuthenticatedPrincipal,
        scope: &'static str,
        make: Make,
    ) -> RequestInput<NGResult<U>>
    where
        T: Send + 'static,
        U: Send + 'static,
        Make: FnOnce(T, String, Arc<ControlCoordinator>, RequestInput<()>) -> Work + Send + 'static,
        Work: Future<Output = NGResult<U>> + Send + 'static,
    {
        let authority = Arc::clone(&self.authentication);
        self.coordinator
            .owned_input(input, move |request, owner, context| async move {
                if principal.bootstrap_required {
                    return Err(AuthError::PasswordChangeRequired.into());
                }
                let session = authority.session_lease(&principal).await?;
                if session.cancellation.is_cancelled() {
                    return Err(AuthError::InvalidSession.into());
                }
                let decision = authority
                    .authorize(
                        principal.user_id,
                        principal.credential_generation,
                        &Permission::Any(vec![
                            Permission::AnyRole(vec![rbac::SYSTEM_ADMIN_ROLE_CODE.into()]),
                            Permission::Scope(scope.into()),
                        ]),
                    )
                    .await?;
                if !decision.allowed || !authority.control_ready() {
                    return Err(AuthError::Forbidden.into());
                }
                context.check().map_err(|_| NGError::ServiceUnavailable)?;
                let principal = context
                    .storage_credit()
                    .format(format_args!("user:{}", principal.user_id))
                    .map_err(|_| NGError::DataAdmission)?;
                let result = make(request, principal, owner, context).await;
                drop(session);
                result
            })
            .await
    }

    /// Durable operator reconciliation runs under the original typed request owner.
    pub(crate) async fn reconcile(
        &self,
        id: OperationId,
        input: RequestInput<ReconcileControlRequest>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlOperation>> {
        self.administer(
            input,
            principal,
            "control:reconcile",
            move |request, principal, owner, context| async move {
                owner
                    .reconcile(
                        id,
                        principal,
                        request.expected_fingerprint,
                        request.reason,
                        request.evidence,
                        context.storage_credit(),
                    )
                    .await
            },
        )
        .await
    }

    /// Create a physical authority only inside the retained, freshly authorized worker.
    pub(crate) async fn create_authority(
        &self,
        input: RequestInput<CreateControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlAuthority>> {
        let authorities = Arc::clone(&self.authorities);
        self.administer(
            input,
            principal,
            "control:engineer",
            move |request, principal, owner, context| async move {
                authorities
                    .create(
                        request.authority_id,
                        request.label,
                        &principal,
                        owner.capacity(),
                        context.storage_credit(),
                    )
                    .await
            },
        )
        .await
    }

    /// Verify exactly the operator's displayed authority revision in the actual mutation owner.
    pub(crate) async fn verify_authority(
        &self,
        id: PhysicalAuthorityId,
        input: RequestInput<VerifyControlAuthority>,
        principal: AuthenticatedPrincipal,
        invalidate: bool,
    ) -> RequestInput<NGResult<ControlAuthority>> {
        let authorities = Arc::clone(&self.authorities);
        self.administer(
            input,
            principal,
            "control:engineer",
            move |request, principal, owner, context| async move {
                let revision = request
                    .expected_revision
                    .parse::<AuthorityRevision>()
                    .map_err(|reason| NGError::ConfigurationError(reason.into()))?;
                let verification = ControlVerification {
                    principal,
                    reason: request.reason,
                    evidence: request.evidence,
                };
                let limits = owner.capacity();
                let receiving = context.storage_credit();
                if invalidate {
                    authorities
                        .invalidate(id, revision, verification, limits, receiving)
                        .await
                } else {
                    authorities
                        .verify(id, revision, verification, limits, receiving)
                        .await
                }
            },
        )
        .await
    }

    /// Persist a route proposal after current authorization and canonical revision validation.
    pub(crate) async fn propose_route(
        &self,
        id: DeviceId,
        input: RequestInput<ProposeControlRoute>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlRouteBinding>> {
        let authorities = Arc::clone(&self.authorities);
        self.administer(
            input,
            principal,
            "control:engineer",
            move |request, principal, owner, context| async move {
                let revision = request
                    .expected_revision
                    .as_deref()
                    .map(str::parse::<BindingRevision>)
                    .transpose()
                    .map_err(|reason| NGError::ConfigurationError(reason.into()))?;
                let proposal = ControlRouteProposal {
                    authority_id: request.authority_id,
                    channel_id: request.channel_id.try_into().map_err(|_| {
                        NGError::ConfigurationError("positive route channel required".into())
                    })?,
                    device_id: id,
                    expected_revision: revision,
                    route_snapshot: request.route_snapshot,
                };
                authorities
                    .propose_route(
                        proposal,
                        &principal,
                        &request.reason,
                        owner.capacity(),
                        context.storage_credit(),
                    )
                    .await
            },
        )
        .await
    }

    /// Verify a route without releasing its input while the database task remains accepted.
    pub(crate) async fn verify_route(
        &self,
        id: DeviceId,
        input: RequestInput<VerifyControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlRouteBinding>> {
        let authorities = Arc::clone(&self.authorities);
        self.administer(
            input,
            principal,
            "control:engineer",
            move |request, principal, owner, context| async move {
                let revision = request
                    .expected_revision
                    .parse::<BindingRevision>()
                    .map_err(|reason| NGError::ConfigurationError(reason.into()))?;
                let verification = ControlVerification {
                    principal,
                    reason: request.reason,
                    evidence: request.evidence,
                };
                authorities
                    .verify_route(
                        id,
                        revision,
                        verification,
                        owner.capacity(),
                        context.storage_credit(),
                    )
                    .await
            },
        )
        .await
    }

    /// Resolve only after checking the original idempotency intent, including while offline.
    async fn submit_resolved(
        &self,
        request: ControlRequest,
        caller: ControlCaller,
        source: Option<Arc<AppActor>>,
        input_credit: Shared<DataLease>,
    ) -> NGResult<ControlOperation> {
        let preflight = self.coordinator.admit_preflight(&input_credit)?;
        if let Some(delivery) = &caller.broker {
            if !source.as_ref().is_some_and(|source| {
                source.app_id() == i32::from(delivery.app)
                    && source.configuration_revision() == u64::from(delivery.revision)
            }) {
                return Err(NGError::ServiceUnavailable);
            }
            input_credit
                .grow(delivery.backing())
                .map_err(|_| NGError::DataAdmission)?;
        }
        let client_request = ClientIntent::receive(
            &request,
            &caller,
            self.coordinator.capacity().max_request_bytes,
            &input_credit,
        )?;
        if let Some(existing) = self
            .coordinator
            .existing(
                &caller.principal,
                &caller.scope,
                &caller.idempotency_key,
                &client_request,
                caller.broker.as_deref(),
                &input_credit,
            )
            .await?
        {
            return existing
                .transfer(&input_credit)
                .map_err(|_| NGError::DataAdmission);
        }
        if caller
            .broker
            .as_ref()
            .is_some_and(|source| !source.timely(Utc::now()))
        {
            return Err(NGError::BrokerRefused(Refusal::Expired));
        }
        self.authentication.refresh().await?;
        if !self.authentication.control_ready() {
            return Err(NGError::ServiceUnavailable);
        }
        let matches_principal = match (&caller.user, &source) {
            (Some(user), None) => {
                let expected = input_credit
                    .budget()
                    .format(format_args!("user:{}", user.user_id))
                    .map_err(|_| NGError::DataAdmission)?;
                caller.principal == *expected
            }
            (None, Some(app)) => {
                let expected = input_credit
                    .budget()
                    .format(format_args!("app:{}", app.app_id()))
                    .map_err(|_| NGError::DataAdmission)?;
                caller.principal == *expected
            }
            _ => false,
        };
        if !matches_principal {
            return Err(NGError::Authentication(AuthError::Forbidden));
        }
        let admission = self.coordinator.admit()?;
        preflight.release();
        let timeout = self.coordinator.timeout(caller.timeout_ms)?;
        let deadline = caller
            .received_at
            .checked_add(timeout)
            .ok_or_else(|| NGError::ConfigurationError("Control deadline overflow".into()))?;
        // Transfer the canonical original once. Business resolution borrows the typed request.
        // Earlier misses/refusals retire its temporary owner without accumulation.
        let client_request = client_request
            .transfer(&input_credit)
            .map_err(|_| NGError::DataAdmission)?;
        timeout_at(
            TokioInstant::from_std(deadline),
            self.resolve_and_launch(
                request,
                caller,
                ControlIngress {
                    source,
                    input_credit,
                },
                client_request,
                deadline,
                admission,
            ),
        )
        .await
        .map_err(|_| NGError::Timeout(Duration::ZERO))?
    }

    async fn resolve_and_launch(
        &self,
        request: ControlRequest,
        caller: ControlCaller,
        ingress: ControlIngress,
        client_request: OriginalIntent,
        deadline: Instant,
        admission: ControlAdmission,
    ) -> NGResult<ControlOperation> {
        let ControlIngress {
            source,
            input_credit,
        } = ingress;
        let execution = if let Some(user) = &caller.user {
            let permission = match &request {
                ControlRequest::PointWrite { .. } | ControlRequest::DevicePointWrite { .. } => {
                    Permission::operation(EntityType::Point, Operation::WritePoint, "point:execute")
                }
                _ => Permission::Any(vec![
                    Permission::AnyRole(vec![rbac::SYSTEM_ADMIN_ROLE_CODE.into()]),
                    Permission::Resource {
                        resource: EntityType::Action.to_string(),
                        operation: Operation::DoAction.to_string(),
                    },
                ]),
            };
            ControlExecution::User(ControlUserAuthorization {
                authority: Arc::clone(&self.authentication),
                lease: self
                    .authentication
                    .control_lease(user, permission, Box::new(admission))
                    .await?,
            })
        } else {
            ControlExecution::App {
                _admission: admission,
            }
        };
        let (device_id, selected) = self.resolve_device(&request, &input_credit).await?;
        let channel_id = selected.channel_id();
        if caller
            .expected_target
            .channel_id
            .is_some_and(|expected| i32::from(expected) != channel_id)
            || caller
                .expected_target
                .device_id
                .is_some_and(|expected| expected != device_id)
        {
            return Err(NGError::ConfigurationConflict(
                "Displayed control target does not match the resolved device and channel".into(),
            ));
        }
        // Readers may control unrelated objects concurrently; configuration replaces the whole owner.
        let permit = self
            .southward
            .runtime
            .index
            .channel_gate(channel_id)
            .read_owned()
            .await;
        // Keep the configuration permit through resolution and release the index shards.
        // A disconnect updates those shards while holding the ingress fence.
        let requested_name = match &request {
            ControlRequest::DevicePointWrite { device_name, .. } => Some(device_name.as_str()),
            ControlRequest::DeviceAction { device_name, .. } => device_name.as_deref(),
            ControlRequest::Action { .. } | ControlRequest::PointWrite { .. } => None,
        };
        let driver =
            self.southward
                .runtime_index()
                .control_driver(device_id, &selected, requested_name)?;
        let device = selected;
        let channel = self
            .southward
            .get_channel(channel_id)
            .filter(|channel| channel.state.phase.is_connected())
            .ok_or(NGError::ServiceUnavailable)?;
        if caller
            .expected_configuration_revision
            .is_some_and(|expected| u64::from(expected) != channel.configuration_revision)
        {
            return Err(NGError::ConfigurationConflict(
                "Control configuration revision changed".into(),
            ));
        }
        let generation = channel
            .ingress
            .installed_association()?
            .ok_or(NGError::ServiceUnavailable)?;
        let channel_config = Arc::clone(&channel.config);
        let registration = Arc::clone(&channel.registration);
        let ingress = Arc::clone(&channel.ingress);
        let driver_label = Arc::clone(&channel.driver_label);
        let configuration_revision = channel.configuration_revision;
        drop(channel);
        let activation = self
            .activation
            .read(channel_id, &input_credit)
            .await
            .map_err(|error| match error {
                ActivationReadError::Capacity => NGError::DataAdmission,
                error => input_credit
                    .format(format_args!(
                        "Control activation evidence is unavailable: {error}"
                    ))
                    .map(NGError::InvalidStateError)
                    .unwrap_or(NGError::DataAdmission),
            })?
            .ok_or_else(|| {
                NGError::ConfigurationConflict("Control channel has no activation evidence".into())
            })?;
        if !activation.active_at(configuration_revision)? {
            return Err(NGError::ConfigurationConflict("The desired configuration must be fully active before a new control can be resolved".into()));
        }
        drop(activation);
        let DriverInstallation {
            record,
            identity: desired_artifact,
        } = self
            .driver_artifacts
            .driver_installation(channel_config.driver_id(), &input_credit)
            .await?
            .ok_or_else(|| {
                NGError::ConfigurationConflict("The control driver registration was removed".into())
            })?;
        drop(record);
        if *desired_artifact != *registration.identity() {
            return Err(NGError::ConfigurationConflict(
                "The active driver image differs from the verified registration".into(),
            ));
        }
        drop(desired_artifact);
        let (invocation, target_snapshot) =
            self.resolve_invocation(&request, device_id, &input_credit)?;
        let grant = source
            .as_ref()
            .map(|app| -> NGResult<Grant> {
                Ok(Grant {
                    app_id: app.app_id().try_into()?,
                    app_revision: app.configuration_revision().try_into()?,
                    device_id,
                    target: target_snapshot.object(),
                })
            })
            .transpose()?;
        let manager = Arc::clone(&self.southward);
        let revision = ConfigurationRevision::try_from(configuration_revision)
            .map_err(|_| NGError::InvalidStateError("invalid control revision".into()))?;
        let live = Arc::clone(&ingress);
        let northward = Arc::clone(&self.northward);
        let source_cancel = source.as_ref().map(|source| source.control_cancellation());
        let generation_receiving = input_credit.clone();
        let check_authority: Arc<dyn Fn() -> DriverResult<()> + Send + Sync> =
            Arc::new(move || {
                if live.generation().map_err(|error| {
                    generation_receiving
                        .format(format_args!("{error}"))
                        .map(DriverError::InvalidStateError)
                        .unwrap_or(DriverError::DataAdmission)
                })? != generation
                {
                    return Err(DriverError::InvalidStateError(
                        "Control association generation changed".into(),
                    ));
                }
                if source.as_ref().is_some_and(|source| {
                    !northward.permits_device_control(source, device_id.into())
                }) || grant.is_some_and(|item| {
                    !manager.runtime.index.authorized(channel_id, revision, item)
                }) {
                    return Err(DriverError::ControlAuthorityRevoked);
                }
                Ok(())
            });
        check_authority().map_err(|error| driver_error(error, &input_credit))?;
        let route = self
            .authorities
            .retained_route(device_id, &input_credit)
            .await?
            .filter(|route| {
                route.state == ControlVerificationState::Verified
                    && route.authority_revision.is_some()
            })
            .ok_or(NGError::ControlRouteUnavailable)?;
        let limits = *self.coordinator.capacity();
        let binding_bytes = usize::try_from(limits.max_binding_bytes)?;
        let request = invocation.binding_request(device.as_ref());
        let resolved: DriverResult<_> = (|| match driver.backend() {
            ComponentBackend::Native(driver) => {
                let request = driver.control_request(request, &input_credit)?;
                let binding = driver
                    .object
                    .resolve_control_binding(
                        &request.view(),
                        NativeControlAuthority {
                            id: route.authority_id,
                            max_footprints: limits.max_footprints,
                            max_binding_bytes: binding_bytes,
                        },
                        &input_credit,
                    )
                    .map_err(|error| match error {
                        FactoryError::BindingDiagnostic(message) => message
                            .transfer(&input_credit)
                            .map(DriverError::ConfigurationError)
                            .unwrap_or(DriverError::DataAdmission),
                        other => driver_failure(other),
                    })?;
                binding
                    .transfer(&input_credit)
                    .map_err(|_| DriverError::DataAdmission)
            }
            ComponentBackend::Fixture(driver) => {
                driver.resolve_control_binding(route.authority_id, request)
            }
        })();
        let binding = resolved
            .map_err(|error| driver_error(error, &input_credit))?
            .normalize(limits.max_footprints, binding_bytes)
            .map_err(|error| {
                input_credit
                    .format(format_args!("{error}"))
                    .map(NGError::ConfigurationError)
                    .unwrap_or(NGError::DataAdmission)
            })?;
        let mixed = self
            .authorities
            .requires_whole_authority(route.authority_id, &input_credit)
            .await?
            && !matches!(
                binding.footprints.as_slice(),
                [ControlFootprint::WholeAuthority]
            );
        let mut exclusion = binding.clone();
        if mixed {
            // A cross-protocol exclusion cannot replace the driver's real node table.
            exclusion.footprints = vec![ControlFootprint::WholeAuthority];
        }
        let artifact = registration.identity();
        input_credit.grow(
            [
                artifact.checksum.len(),
                artifact.driver_type.len(),
                artifact.version.len(),
                artifact.boot_contract.len(),
                artifact.sdk_version.len(),
                size_of::<Resolution>() + 2 * size_of::<usize>(),
            ]
            .into_iter()
            .try_fold(0usize, usize::checked_add)
            .ok_or(NGError::DataAdmission)?,
        )?;
        let target_snapshot = Arc::new(Resolution {
            driver_artifact: artifact.clone(),
            association: generation,
            channel_id: channel_id.try_into()?,
            device_id,
            device_name: input_credit.format(format_args!("{}", device.device_name()))?,
            channel_name: input_credit.format(format_args!("{}", channel_config.name()))?,
            protocol_binding: mixed.then(|| binding.clone()),
            target: target_snapshot,
        });
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(NGError::Timeout(Duration::ZERO))?;
        let binding_revision = route.revision;
        let registration = ControlRegistration {
            broker: caller.broker,
            session: caller
                .user
                .as_ref()
                .map(ControlRegistrationSession::try_from)
                .transpose()?,
            operation_id: Uuid::new_v4()
                .try_into()
                .map_err(|_| NGError::ServiceUnavailable)?,
            principal: caller.principal,
            scope: caller.scope,
            idempotency_key: caller.idempotency_key,
            client_request,
            channel_id: target_snapshot.channel_id,
            device_id: target_snapshot.device_id,
            target_snapshot,
            authority_binding_revision: binding_revision,
            binding: exclusion,
            configuration_revision: revision,
            deadline: Utc::now()
                + ChronoDuration::from_std(remaining).map_err(|error| {
                    input_credit
                        .format(format_args!("{error}"))
                        .map(NGError::ConfigurationError)
                        .unwrap_or(NGError::DataAdmission)
                })?,
        };
        let target = ControlTarget {
            channel_id: registration.channel_id,
            device_id: registration.device_id,
            binding,
            authority_binding_revision: binding_revision,
            configuration_revision: revision,
            generation,
        };
        let is_point_write = matches!(invocation, Invocation::Point { .. });
        let io_metrics = self.southward.get_channel_metric_handles(channel_id);
        let control_metrics = match self
            .southward
            .metrics_hub
            .register_control_channel_metrics(channel_id, driver_label)
        {
            Ok(metrics) => Some(metrics),
            Err(error) => {
                tracing::warn!(channel_id, %error, "Control metrics registration failed");
                None
            }
        };
        let execution_check = Arc::clone(&check_authority);
        self.coordinator
            .launch(
                ControlLaunch {
                    feedback_store: ingress
                        .require_state_store()
                        .ok()
                        .map_or_else(Weak::new, |store| Arc::downgrade(&store)),
                    input_credit,
                    source_cancel: execution.authorization_cancellation().or(source_cancel),
                    execution,
                    registration,
                    target,
                    deadline,
                    check_authority,
                },
                move |context| async move {
                    let configuration_guard = permit;
                    execution_check()?;
                    context.remaining()?;
                    let started = Instant::now();
                    let result = invocation.execute(driver, device, context, limits).await;
                    let elapsed = started.elapsed();
                    let category = match &result {
                        Ok(
                            ControlOutcome::ServiceAccepted { .. }
                            | ControlOutcome::ProtocolSucceeded { .. },
                        ) => ControlResult::Success,
                        Err(DriverError::Timeout(_)) => ControlResult::Timeout,
                        _ => ControlResult::Fail,
                    };
                    if let Some(metrics) = &control_metrics {
                        if is_point_write {
                            metrics.inc_write_request(category);
                            metrics.observe_write_execute_seconds(category, elapsed.as_secs_f64());
                        } else {
                            metrics.inc_execute_request(category);
                            metrics.observe_execute_seconds(category, elapsed.as_secs_f64());
                        }
                    }
                    if let (Some(metrics), Ok(nanoseconds)) =
                        (&io_metrics, u64::try_from(elapsed.as_nanos()))
                    {
                        if result.is_ok() {
                            metrics.record_io_success(nanoseconds, elapsed.as_secs_f64());
                        } else {
                            metrics.record_io_failed(nanoseconds, elapsed.as_secs_f64());
                        }
                    }
                    drop(configuration_guard);
                    result
                },
            )
            .await
    }

    async fn resolve_device(
        &self,
        request: &ControlRequest,
        receiving: &Shared<DataLease>,
    ) -> NGResult<(DeviceId, Arc<dyn RuntimeDevice>)> {
        let index = self.southward.runtime_index();
        let selected = |id: DeviceId| {
            let device = index
                .devices
                .get(&i32::from(id))
                .filter(|entry| entry.config.id() == i32::from(id))
                .ok_or_else(|| {
                    NGError::ConfigurationError("Control device is unavailable".into())
                })?;
            Ok((id, Arc::clone(&device.config)))
        };
        match request {
            ControlRequest::PointWrite { point_id, .. } => index.select_control_device(|| {
                let point = self
                    .southward
                    .get_runtime_point(i32::from(*point_id))
                    .ok_or(NGError::PointWriteRejected {
                        kind: WritePointErrorKind::NotFound,
                        reason: "Control point is unavailable",
                    })?;
                if point.id() != i32::from(*point_id) {
                    return Err(NGError::ConfigurationConflict(
                        "Control point identity changed".into(),
                    ));
                }
                selected(point.device_id().try_into()?)
            }),
            ControlRequest::Action { action_id, .. } => {
                // Resolve durable ownership without holding any runtime guard across SQL.
                let id = self
                    .actions
                    .control_device_id(*action_id, receiving)
                    .await
                    .map_err(|error| match error {
                        ActionReadError::Storage(error) => NGError::from(error),
                        ActionReadError::Capacity => NGError::DataAdmission,
                        ActionReadError::PageCount(cause) => {
                            NGError::InvalidStateError(cause.to_string())
                        }
                    })?
                    .ok_or_else(|| {
                        NGError::ConfigurationError("Control action does not exist".into())
                    })?;
                index.select_control_device(|| selected(id))
            }
            ControlRequest::DevicePointWrite {
                device_id,
                device_name,
                ..
            } => index.resolve_device_identity(*device_id, Some(device_name)),
            ControlRequest::DeviceAction {
                device_id,
                device_name,
                ..
            } => index.resolve_device_identity(*device_id, device_name.as_deref()),
        }
    }

    fn resolve_invocation(
        &self,
        request: &ControlRequest,
        device_id: DeviceId,
        receiving: &Shared<DataLease>,
    ) -> NGResult<(Invocation, ResolvedControlTarget)> {
        let (key, params) = match request {
            ControlRequest::PointWrite { point_id, value } => {
                return self.resolve_point_invocation(*point_id, value, device_id, receiving)
            }
            ControlRequest::DevicePointWrite {
                point_key, value, ..
            } => {
                let entry = self
                    .southward
                    .runtime_index()
                    .control_point(device_id, point_key)
                    .ok_or(NGError::ControlTargetRejected(
                        "Control point key is unavailable",
                    ))?;
                return self.resolve_point_invocation(
                    entry.meta.point_id.try_into()?,
                    value,
                    device_id,
                    receiving,
                );
            }
            ControlRequest::Action { action_id, params } => {
                (ActionLookup::Id(*action_id), Some(params))
            }
            ControlRequest::DeviceAction {
                command, params, ..
            } => (ActionLookup::Command(command), params.as_ref()),
        };
        let action = self
            .southward
            .runtime_index()
            .control_action(device_id, key)?;
        let maximum = usize::try_from(self.coordinator.capacity().max_request_bytes)?;
        if let ActionTarget::OpcuaMethod(binding) = action.target() {
            let (arguments, evidence) = method_arguments(binding, params, maximum, receiving)?;
            receiving.grow(binding.retained_bytes())?;
            let snapshot = ResolvedControlTarget::Method {
                action_id: action.id().try_into()?,
                action_name: receiving.format(format_args!("{}", action.name()))?,
                command: receiving.format(format_args!("{}", action.command()))?,
                binding: binding.clone(),
                arguments: evidence,
            };
            return Ok((Invocation::Method { action, arguments }, snapshot));
        }
        let limits = ActionInputLimits::new(self.coordinator.capacity().max_json_nodes, maximum)
            .map_err(|error| driver_error(error, receiving))?;
        let logical = ActionInputs::new(action.input_parameters(), params, limits)
            .map_err(|error| driver_error(error, receiving))?
            .resolve(&ActionStorage(receiving))
            .map_err(|error| driver_error(error, receiving))?;
        let wire_slots = Layout::array::<NGValue>(logical.len())
            .map_err(|_| NGError::DataAdmission)?
            .size();
        let _wire_credit = receiving
            .budget()
            .reserve(wire_slots)
            .ok_or(NGError::DataAdmission)?;
        let mut wire_values = Vec::new();
        wire_values
            .try_reserve_exact(logical.len())
            .map_err(|_| NGError::DataAdmission)?;
        if wire_values.capacity() != logical.len() {
            return Err(NGError::DataAdmission);
        }
        // The combined intent and document limit belongs to registration.
        let mut payload_bytes = 0;
        for (parameter, value) in logical.iter() {
            let wire = ValueCodec::logical_to_wire_value(
                value,
                parameter.logical_data_type(),
                parameter.wire_data_type(),
                parameter.transform(),
            )?;
            payload_bytes = action_payload_bytes(payload_bytes, value, &wire, maximum)?;
            wire_values.push(wire);
        }
        receiving.grow(
            Layout::array::<Parameter>(logical.len())
                .map_err(|_| NGError::DataAdmission)?
                .size(),
        )?;
        let mut parameters = Vec::new();
        parameters
            .try_reserve_exact(logical.len())
            .map_err(|_| NGError::DataAdmission)?;
        for ((parameter, value), wire) in logical.iter().zip(&wire_values) {
            parameters.push(Parameter {
                key: receiving.format(format_args!("{}", parameter.key()))?,
                logical: value.clone().try_into()?,
                wire: wire.clone().try_into()?,
            });
        }
        let snapshot = ResolvedControlTarget::ParameterAction {
            action_id: action.id().try_into()?,
            action_name: receiving.format(format_args!("{}", action.name()))?,
            command: receiving.format(format_args!("{}", action.command()))?,
            parameters,
        };
        let parameters = logical
            .apply_wire(&mut wire_values)
            .map_err(|error| driver_error(error, receiving))?;
        Ok((Invocation::Action { action, parameters }, snapshot))
    }

    fn resolve_point_invocation(
        &self,
        point_id: PointId,
        value: &ControlValue,
        device_id: DeviceId,
        receiving: &Shared<DataLease>,
    ) -> NGResult<(Invocation, ResolvedControlTarget)> {
        let (meta, point) = self
            .southward
            .get_point_entry(point_id.into())
            .filter(|(meta, _)| meta.device_id == i32::from(device_id))
            .ok_or_else(|| {
                NGError::ConfigurationConflict("Control point changed during resolution".into())
            })?;
        if !matches!(meta.access_mode, AccessMode::Write | AccessMode::ReadWrite) {
            return Err(NGError::PointWriteRejected {
                kind: WritePointErrorKind::NotWritable,
                reason: "Point is not writable",
            });
        }
        let logical = match value {
            ControlValue::Json(value) => PointLogical::receive(
                JsonScalar::new(meta.logical_data_type(), value),
                receiving.budget(),
            )?,
            ControlValue::Typed(value) => PointLogical::Incoming(value),
        };
        validate_value(logical.value(), point.as_ref())?;
        let wire_value = ValueCodec::logical_to_wire_value(
            logical.value(),
            meta.logical_data_type(),
            point.wire_data_type(),
            point.transform(),
        )?;
        if !logical.value().shares_backing(&wire_value) {
            return Err(NGError::DataAdmission);
        }
        let snapshot = ResolvedControlTarget::Point {
            point_id,
            point_key: receiving.format(format_args!("{}", meta.point_key))?,
            point_name: receiving.format(format_args!("{}", meta.point_name))?,
            logical: logical.value().clone().try_into()?,
            wire: wire_value.clone().try_into()?,
        };
        Ok((
            Invocation::Point {
                point,
                value: wire_value,
                backing: logical.into_backing(receiving),
            },
            snapshot,
        ))
    }

    /// Observation is read independently; it never changes a protocol execution result.
    pub(crate) async fn details(
        &self,
        history: &dyn ControlHistoryReader,
        id: OperationId,
        retention: &InputRetention,
    ) -> NGResult<Option<ControlOperationDetails>> {
        let receiving = retention.storage_credit();
        let Some(ControlHistorySnapshot {
            operation,
            events,
            feedback,
        }) = history.snapshot(id, retention).await?
        else {
            return Ok(None);
        };
        let resolution = &operation.target_snapshot.resolution;
        let point_id = match &resolution.target {
            ResolvedControlTarget::Point { point_id, .. } => Some(i32::from(*point_id)),
            _ => None,
        };
        let current_observation = point_id
            .map(|point_id| {
                // Do not wait on ingress while holding the channel index.
                // The durable history remains readable across a session switch.
                let Ok(binding_guard) = self
                    .southward
                    .runtime
                    .index
                    .channel_gate(i32::from(operation.channel_id))
                    .try_read_owned()
                else {
                    return Ok(None);
                };
                let Some(channel) = self.southward.get_channel(i32::from(operation.channel_id))
                else {
                    return Ok(None);
                };
                if channel.configuration_revision != u64::from(operation.configuration_revision)
                    || channel.registration.identity() != &resolution.driver_artifact
                    || channel.ingress.installed_association().ok().flatten()
                        != Some(resolution.association)
                {
                    return Ok(None);
                }
                let ingress = Arc::clone(&channel.ingress);
                drop(channel);
                let Some(meta) = self.southward.get_point_meta(point_id) else {
                    return Ok(None);
                };
                if meta.channel_id != i32::from(operation.channel_id)
                    || meta.device_id != i32::from(operation.device_id)
                {
                    return Ok(None);
                }
                let observation = self.southward.receive_point(
                    i32::from(operation.device_id),
                    point_id,
                    receiving,
                )?;
                let current = observation.filter(|sample| {
                    sample.origin.config_epoch == Some(resolution.association.config_epoch)
                        && sample.origin.session_epoch == Some(resolution.association.session_epoch)
                        && ingress.installed_association().ok().flatten()
                            == Some(resolution.association)
                });
                drop(binding_guard);
                Ok::<_, NGError>(current)
            })
            .transpose()?
            .flatten();
        Ok(Some(ControlOperationDetails {
            can_cancel: operation.cancellation.is_none()
                && operation.deadline > Utc::now()
                && operation
                    .state
                    .permits_operator_cancel(operation.phase, operation.phase_mask)
                && operation
                    .target_snapshot
                    .resolution
                    .protocol(&operation.binding)
                    .supports_operator_cancellation()
                && self.coordinator.has_live_owner(id),
            operation,
            events,
            feedback,
            current_observation,
        }))
    }
}

/// Reject impossible evidence before entering a driver. Logical and wire values
/// can share storage but both occur in the persisted document. This lower bound
/// counts their text and hex payloads without encoding either value a second time.
/// The repository still checks the complete escaped document and envelope.
fn action_payload_bytes(
    used: usize,
    logical: &NGValue,
    wire: &NGValue,
    limit: usize,
) -> NGResult<usize> {
    [logical, wire]
        .into_iter()
        .try_fold(used, |total, value| {
            let bytes = match value {
                NGValue::String(text) => text.len(),
                NGValue::Binary(data) => data.len().checked_mul(2)?,
                _ => 0,
            };
            total.checked_add(bytes)
        })
        .filter(|total| *total <= limit)
        .ok_or_else(|| NGError::ResourceExhausted("Resolved action evidence bytes".into()))
}

/// Reject lossy bounds and non-finite input before any control claim is acquired.
fn validate_value(value: &NGValue, point: &dyn RuntimePoint) -> NGResult<()> {
    if !value.validate_datatype(point.logical_data_type()) {
        return Err(NGError::PointWriteRejected {
            kind: WritePointErrorKind::TypeMismatch,
            reason: "Control point type mismatch",
        });
    }
    if matches!(value, NGValue::Float32(value) if !value.is_finite())
        || matches!(value, NGValue::Float64(value) if !value.is_finite())
    {
        return Err(NGError::PointWriteRejected {
            kind: WritePointErrorKind::OutOfRange,
            reason: "Non-finite control values are forbidden",
        });
    }
    let range = TypedRange::new(
        point.logical_data_type(),
        point.min_value(),
        point.max_value(),
    )
    .map_err(|cause| NGError::ConfigurationError(cause.to_string()))?;
    if range.check(value).is_err() {
        return Err(NGError::PointWriteRejected {
            kind: WritePointErrorKind::OutOfRange,
            reason: "Control value is outside its configured range",
        });
    }
    Ok(())
}

fn driver_error(error: DriverError, receiving: &DataLease) -> NGError {
    // Resolution validates intent before registration and before any physical send.
    // Keep denied inputs distinguishable from failures of the native execution path.
    match error {
        DriverError::DataAdmission => NGError::DataAdmission,
        DriverError::WriteValue(error) => NGError::WireWriteValue(error),
        DriverError::ControlAuthorityRevoked => AuthError::Forbidden.into(),
        DriverError::ValidationError(message) | DriverError::ConfigurationError(message) => {
            NGError::ConfigurationError(message)
        }
        DriverError::ServiceUnavailable
        | DriverError::Unreachable(_)
        | DriverError::ShutdownIncomplete { .. } => NGError::ServiceUnavailable,
        DriverError::ResourceExhausted { resource } => NGError::ResourceExhausted(resource),
        DriverError::InvalidStateError(message) => NGError::ConfigurationConflict(message),
        other => receiving
            .format(format_args!("{other}"))
            .map(NGError::DriverError)
            .unwrap_or(NGError::DataAdmission),
    }
}

/// A size-limited writer rejects oversized requests before allocating an unbounded JSON copy.
struct RequestBytes {
    bytes: Vec<u8>,
    limit: usize,
    exhausted: bool,
}
impl RequestBytes {
    /// Keep the original capped growth rule for the three actual writer consumers.
    fn replacement_capacity(&self, required: usize) -> usize {
        self.bytes
            .capacity()
            .saturating_mul(2)
            .max(required)
            .min(self.limit)
    }
}

impl Write for RequestBytes {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exhausted = true;
            return Err(IoError::other("Control request byte budget exceeded"));
        }
        let required = self.bytes.len() + bytes.len();
        if required > self.bytes.capacity() {
            let capacity = self.replacement_capacity(required);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|error| {
                    self.exhausted = true;
                    IoError::other(error)
                })?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
/// A bounded producer for the immutable original intent.
struct ControlJsonBytes {
    writer: RequestBytes,
    admission_refused: bool,
    backing: ByteLease,
    /// Closed native serializer/IO message payload work, not private error-box layout.
    _diagnostic_work: ByteLease,
}

impl ControlJsonBytes {
    /// Admit the closed serializer diagnostics before a native error can be constructed.
    fn new(original: &ByteBudget, limit: usize) -> NGResult<Self> {
        let maximum = "Non-finite control input is forbidden"
            .len()
            .max("Control request byte budget exceeded".len());
        let peak = maximum
            .checked_mul(2)
            .map(|replacement| replacement.max(8))
            .and_then(|replacement| maximum.checked_add(replacement))
            .ok_or(NGError::DataAdmission)?;
        let diagnostic_work = original.reserve(peak).ok_or(NGError::DataAdmission)?;
        Ok(Self {
            writer: RequestBytes {
                bytes: Vec::new(),
                limit,
                exhausted: false,
            },
            admission_refused: false,
            backing: ByteLease::new(original.clone()),
            _diagnostic_work: diagnostic_work,
        })
    }

    /// Map the original native writer outcome while keeping its live message owner.
    fn encode(
        mut self,
        source: &ClientIntent<'_>,
        receiving: &Shared<DataLease>,
        output: &mut ByteLease,
    ) -> NGResult<OriginalIntent> {
        let serialized = serde_json::to_writer(&mut self, source);
        match serialized {
            Err(error) if self.admission_refused => {
                drop(error);
                Err(NGError::DataAdmission)
            }
            Err(error) if self.writer.exhausted => {
                drop(error);
                let text = receiving
                    .format(format_args!("Control JSON bytes"))
                    .map_err(|_| NGError::DataAdmission)?;
                Err(NGError::ResourceExhausted(text))
            }
            Err(error) => {
                let text = receiving
                    .format(format_args!("{error}"))
                    .map_err(|_| NGError::DataAdmission)?;
                drop(error);
                Err(NGError::ConfigurationError(text))
            }
            Ok(()) => {
                let mut structure = Structure::default();
                if !structure.observe(&self.writer.bytes, 64, usize::MAX) || !structure.complete() {
                    return Err(NGError::ResourceExhausted(
                        receiving.format(format_args!("Control JSON depth"))?,
                    ));
                }
                let bytes = self
                    .writer
                    .bytes
                    .len()
                    .checked_add(4 * size_of::<usize>())
                    .ok_or(NGError::DataAdmission)?;
                if !output.grow(bytes) {
                    return Err(NGError::DataAdmission);
                }
                let text =
                    String::from_utf8(self.writer.bytes).map_err(|_| NGError::DataAdmission)?;
                OriginalIntent::try_from(text).map_err(NGError::Json)
            }
        }
    }
}

impl Write for ControlJsonBytes {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        // Preserve the native writer's business-limit verdict before any new growth.
        if bytes.len() > self.writer.limit.saturating_sub(self.writer.bytes.len()) {
            return self.writer.write(bytes);
        }
        let required = self.writer.bytes.len() + bytes.len();
        if required > self.writer.bytes.capacity() {
            let replacement = self.writer.replacement_capacity(required);
            // The previous buffer remains live until try_reserve_exact replaces it.
            if !self.backing.grow(replacement) {
                self.admission_refused = true;
                return Err(StdErrorKind::OutOfMemory.into());
            }
        }
        let result = self.writer.write(bytes);
        if !self.backing.shrink_to(self.writer.bytes.capacity()) {
            self.admission_refused = true;
            return Err(StdErrorKind::OutOfMemory.into());
        }
        result
    }

    fn flush(&mut self) -> StdResult<()> {
        self.writer.flush()
    }
}

/// Borrow the request while encoding so budget checks precede copying variable payloads.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientIntent<'a> {
    expected_target: &'a ControlTargetExpectation,
    request: &'a ControlRequest,
    timeout_ms: Option<u64>,
    expected_configuration_revision: Option<ConfigurationRevision>,
}

impl<'a> ClientIntent<'a> {
    /// Receive only this exact client envelope with its original native byte/parser semantics.
    fn receive(
        request: &'a ControlRequest,
        caller: &'a ControlCaller,
        maximum: u64,
        receiving: &Shared<DataLease>,
    ) -> NGResult<BackingOwner<OriginalIntent, ByteLease>> {
        let intent = Self {
            request,
            timeout_ms: caller.timeout_ms,
            expected_target: &caller.expected_target,
            expected_configuration_revision: caller.expected_configuration_revision,
        };
        let mut output = ByteLease::new(receiving.budget().clone());
        let bytes = ControlJsonBytes::new(receiving.budget(), usize::try_from(maximum)?)?;
        bytes
            .encode(&intent, receiving, &mut output)
            .map(|value| BackingOwner::new(value, output))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/control_runtime.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/control_runtime/replay_input.rs"]
mod replay_input_tests;

#[cfg(test)]
#[path = "../../tests/unit/control_runtime/resolution.rs"]
mod resolution_tests;

#[cfg(test)]
#[path = "../../tests/unit/control_runtime/finite_error.rs"]
mod finite_error_tests;
