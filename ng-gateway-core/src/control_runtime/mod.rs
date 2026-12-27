//! Resolve authenticated intent against one runtime generation before durable dispatch.

#[cfg(test)]
use crate::request_input_fixture;
use json_copy::Source;
mod resolution;
use resolution::{ActionStorage, ControlJson, PointBacking, PointLogical, TargetSnapshot};

use crate::{
    configuration::ChannelOperationGates,
    control::{
        admission::ControlAdmission, ControlCoordinator, ControlExecution, ControlLaunch,
        ControlUserAuthorization,
    },
    native_operation::ComponentBackend,
    northward::{actor::AppActor, manager::NGNorthwardManager},
    southward::native_driver::{driver_failure, RuntimeDriver},
    southward::NGSouthwardManager,
};

use chrono::{Duration as ChronoDuration, Utc};
use ng_gateway_common::metrics::control::ControlResult;
use ng_gateway_domain::{
    authentication::{
        AuthenticatedPrincipal, AuthenticationAuthority, ControlRegistrationSession, Permission,
    },
    domain::{
        configuration::ConfigurationRevision,
        control::{
            access::{Grant, Subject},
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
    json_copy::{self, CopyError},
    ports::{
        control_binding::ControlAuthorityStore,
        control_history::{ControlHistoryReader, ControlHistorySnapshot},
        driver_registration::{DriverArtifactReader, DriverInstallation},
    },
    rbac,
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_error::control::WritePointErrorKind;
use ng_gateway_models::{
    control::{
        binding::{ControlFootprint, PhysicalAuthorityId},
        method::{ActionTarget, MethodBinding, MethodInput},
    },
    value::{data_type::DataType, NGValue},
};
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
#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use std::{
    alloc::Layout,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::Arc,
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
    gates: Arc<ChannelOperationGates>,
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
        id: Uuid,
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
            let operation = self
                .coordinator
                .get(id, request.storage_credit())
                .await?
                .ok_or_else(|| {
                    request
                        .storage_credit()
                        .format(format_args!("Original control operation is absent"))
                        .map(NGError::ConfigurationError)
                        .unwrap_or(NGError::DataAdmission)
                })?;
            let expected_principal = request
                .storage_credit()
                .budget()
                .format(format_args!("user:{}", principal.user_id))
                .map_err(|_| NGError::DataAdmission)?;
            if operation.principal != *expected_principal {
                return Err(AuthError::Forbidden.into());
            }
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
            Ok::<_, NGError>(decision.policy_revision)
        }
        .await;
        match checked {
            Ok(revision) => {
                self.coordinator
                    .request_cancellation(id, request, principal, revision)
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
        gates: Arc<ChannelOperationGates>,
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
            gates,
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
        id: Uuid,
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
                let revision =
                    u64::from(request.expected_revision.parse::<ConfigurationRevision>()?);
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
        id: i32,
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
                    .map(str::parse::<ConfigurationRevision>)
                    .transpose()?
                    .map(u64::from);
                let proposal = ControlRouteProposal {
                    authority_id: request.authority_id,
                    channel_id: request.channel_id,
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
        id: i32,
        input: RequestInput<VerifyControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlRouteBinding>> {
        let authorities = Arc::clone(&self.authorities);
        self.administer(
            input,
            principal,
            "control:engineer",
            move |request, principal, owner, context| async move {
                let revision =
                    u64::from(request.expected_revision.parse::<ConfigurationRevision>()?);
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
                &input_credit,
            )
            .await?
        {
            return existing
                .transfer(&input_credit)
                .map_err(|_| NGError::DataAdmission);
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
        // This actual Value now enters the retained resolution/invocation input.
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
        client_request: Value,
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
        let device_id = self.resolve_device(&request, &input_credit).await?;
        let device = self
            .southward
            .get_device(device_id)
            .ok_or_else(|| NGError::ConfigurationError("Control device is unavailable".into()))?;
        let channel_id = device.config.channel_id();
        if caller
            .expected_target
            .channel_id
            .is_some_and(|expected| expected != channel_id)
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
        let permit = self.gates.lock_for(channel_id).read_owned().await;
        let device = self
            .southward
            .get_device(device_id)
            .filter(|device| device.config.channel_id() == channel_id)
            .ok_or_else(|| {
                NGError::ConfigurationConflict("Device moved during resolution".into())
            })?;
        let channel = self
            .southward
            .get_channel(channel_id)
            .filter(|channel| channel.state.phase.is_connected())
            .ok_or(NGError::ServiceUnavailable)?;
        if caller
            .expected_configuration_revision
            .is_some_and(|expected| expected != channel.configuration_revision)
        {
            return Err(NGError::ConfigurationConflict(
                "Control configuration revision changed".into(),
            ));
        }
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
        if !activation.active_at(channel.configuration_revision)? {
            return Err(NGError::ConfigurationConflict("The desired configuration must be fully active before a new control can be resolved".into()));
        }
        drop(activation);
        let DriverInstallation {
            record,
            identity: desired_artifact,
        } = self
            .driver_artifacts
            .driver_installation(channel.config.driver_id(), &input_credit)
            .await?
            .ok_or_else(|| {
                NGError::ConfigurationConflict("The control driver registration was removed".into())
            })?;
        drop(record);
        if *desired_artifact != *channel.registration.identity() {
            return Err(NGError::ConfigurationConflict(
                "The active driver image differs from the verified registration".into(),
            ));
        }
        drop(desired_artifact);
        let generation = channel.ingress.generation().map_err(|error| {
            input_credit
                .format(format_args!("{error}"))
                .map(NGError::InvalidStateError)
                .unwrap_or(NGError::DataAdmission)
        })?;
        let (invocation, target_snapshot) =
            self.resolve_invocation(&request, device_id, &input_credit)?;
        let grant = source.as_ref().map(|app| {
            let (subject, target_id) = match &invocation {
                Invocation::Point { point, .. } => (Subject::Point, point.id()),
                Invocation::Action { action, .. } | Invocation::Method { action, .. } => {
                    (Subject::Action, action.id())
                }
            };
            Grant {
                app_id: app.app_id(),
                app_revision: app.configuration_revision(),
                device_id,
                subject,
                target_id,
            }
        });
        let manager = Arc::clone(&self.southward);
        let revision = channel.configuration_revision;
        let ingress = Arc::clone(&channel.ingress);
        let northward = Arc::clone(&self.northward);
        let source_cancel = source.as_ref().map(|source| source.control_cancellation());
        let generation_receiving = input_credit.clone();
        let check_authority: Arc<dyn Fn() -> DriverResult<()> + Send + Sync> =
            Arc::new(move || {
                if ingress.generation().map_err(|error| {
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
                if source
                    .as_ref()
                    .is_some_and(|source| !northward.permits_device_control(source, device_id))
                    || grant.is_some_and(|item| {
                        !manager.runtime.index.authorized(channel_id, revision, item)
                    })
                {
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
        let request = invocation.binding_request(device.config.as_ref());
        let resolved: DriverResult<_> = (|| match device.driver.backend() {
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
        let mut binding = resolved
            .map_err(|error| driver_error(error, &input_credit))?
            .normalize(limits.max_footprints, binding_bytes)
            .map_err(|error| {
                input_credit
                    .format(format_args!("{error}"))
                    .map(NGError::ConfigurationError)
                    .unwrap_or(NGError::DataAdmission)
            })?;
        if self
            .authorities
            .requires_whole_authority(route.authority_id, &input_credit)
            .await?
        {
            // Different driver address spaces cannot prove physical disjointness without an alias model.
            binding.footprints = vec![ControlFootprint::WholeAuthority];
        }
        let target_snapshot = target_snapshot.enrich(
            Source::ResolutionMetadata {
                artifact: channel.registration.identity(),
                config_epoch: generation.config_epoch,
                session_epoch: generation.session_epoch,
                device_name: device.config.device_name(),
                channel_name: channel.config.name(),
                channel_id,
            },
            &input_credit,
        )?;
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(NGError::Timeout(Duration::ZERO))?;
        let registration = ControlRegistration {
            session: caller
                .user
                .as_ref()
                .map(ControlRegistrationSession::try_from)
                .transpose()?,
            operation_id: Uuid::new_v4(),
            principal: caller.principal,
            scope: caller.scope,
            idempotency_key: caller.idempotency_key,
            client_request,
            target_snapshot: target_snapshot.transfer(&input_credit)?,
            channel_id,
            device_id,
            authority_binding_revision: route.revision,
            binding: binding.clone(),
            configuration_revision: channel.configuration_revision,
            deadline: Utc::now()
                + ChronoDuration::from_std(remaining).map_err(|error| {
                    input_credit
                        .format(format_args!("{error}"))
                        .map(NGError::ConfigurationError)
                        .unwrap_or(NGError::DataAdmission)
                })?,
        };
        let target = ControlTarget {
            channel_id,
            device_id,
            binding,
            authority_binding_revision: route.revision,
            configuration_revision: channel.configuration_revision,
            generation,
        };
        let is_point_write = matches!(invocation, Invocation::Point { .. });
        let io_metrics = self.southward.get_channel_metric_handles(channel_id);
        let control_metrics = match self
            .southward
            .metrics_hub
            .register_control_channel_metrics(channel_id, Arc::clone(&channel.driver_label))
        {
            Ok(metrics) => Some(metrics),
            Err(error) => {
                tracing::warn!(channel_id, %error, "Control metrics registration failed");
                None
            }
        };
        let driver = device.driver.clone();
        let device = Arc::clone(&device.config);
        let execution_check = Arc::clone(&check_authority);
        self.coordinator
            .launch(
                ControlLaunch {
                    feedback_store: channel
                        .ingress
                        .require_state_store()
                        .ok()
                        .map_or_else(std::sync::Weak::new, |store| Arc::downgrade(&store)),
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
    ) -> NGResult<i32> {
        match request {
            ControlRequest::PointWrite { point_id, .. } => self
                .southward
                .get_runtime_point(*point_id)
                .map(|point| point.device_id())
                .ok_or(NGError::PointWriteRejected {
                    kind: WritePointErrorKind::NotFound,
                    reason: "Control point is unavailable",
                }),
            ControlRequest::Action { action_id, .. } => self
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
                .ok_or_else(|| NGError::ConfigurationError("Control action does not exist".into())),
            ControlRequest::DevicePointWrite {
                device_id,
                device_name,
                ..
            } => self.resolve_device_identity(*device_id, Some(device_name)),
            ControlRequest::DeviceAction {
                device_id,
                device_name,
                ..
            } => self.resolve_device_identity(*device_id, device_name.as_deref()),
        }
    }

    fn resolve_device_identity(
        &self,
        device_id: Option<i32>,
        device_name: Option<&str>,
    ) -> NGResult<i32> {
        let index = self.southward.runtime_index();
        let mut matches = index
            .devices
            .iter()
            .filter(|device| {
                device_id.is_none_or(|id| id == device.config.id())
                    && device_name.is_none_or(|name| name == device.config.device_name())
            })
            .map(|device| device.config.id());
        let first = matches.next();
        if let Some(first) = first
            .filter(|_| (device_id.is_some() || device_name.is_some()) && matches.next().is_none())
        {
            Ok(first)
        } else {
            Err(NGError::ConfigurationError(
                "Device target is absent, inconsistent or ambiguous".into(),
            ))
        }
    }

    fn resolve_invocation(
        &self,
        request: &ControlRequest,
        device_id: i32,
        receiving: &Shared<DataLease>,
    ) -> NGResult<(Invocation, TargetSnapshot)> {
        match request {
            ControlRequest::PointWrite { point_id, value } => {
                self.resolve_point_invocation(*point_id, value, device_id, receiving)
            }
            ControlRequest::DevicePointWrite {
                point_key, value, ..
            } => {
                let points = self.southward.get_device_points(device_id);
                let mut matches = points.iter().filter(|point| point.key() == point_key);
                let point_id = matches
                    .next()
                    .ok_or_else(|| {
                        NGError::ConfigurationError("Control point key is unavailable".into())
                    })?
                    .id();
                if matches.next().is_some() {
                    return Err(NGError::ConfigurationError(
                        "Control point key is ambiguous".into(),
                    ));
                }
                self.resolve_point_invocation(point_id, value, device_id, receiving)
            }
            ControlRequest::Action { .. } | ControlRequest::DeviceAction { .. } => {
                let actions = self.southward.get_device_actions(device_id);
                let mut matches = actions.iter().filter(|action| match request {
                    ControlRequest::Action { action_id, .. } => action.id() == *action_id,
                    ControlRequest::DeviceAction { command, .. } => action.command() == command,
                    _ => false,
                });
                let action = matches.next().cloned().ok_or_else(|| {
                    NGError::ConfigurationError("Control action is unavailable".into())
                })?;
                if matches.next().is_some() {
                    return Err(NGError::ConfigurationError(
                        "Control command is ambiguous".into(),
                    ));
                }
                let params = match request {
                    ControlRequest::Action { params, .. } => Some(params),
                    ControlRequest::DeviceAction { params, .. } => params.as_ref(),
                    _ => None,
                };
                let maximum = usize::try_from(self.coordinator.capacity().max_request_bytes)?;
                if let ActionTarget::OpcuaMethod(binding) = action.target() {
                    let arguments = method_arguments(binding, params, maximum, receiving)?;
                    let snapshot = TargetSnapshot::receive(
                        ControlJson::Method(&MethodSnapshot {
                            action_id: action.id(),
                            device_id,
                            command: action.command(),
                            binding,
                            arguments: &arguments,
                        }),
                        self.coordinator.capacity().max_request_bytes,
                        receiving,
                    )?;
                    return Ok((Invocation::Method { action, arguments }, snapshot));
                }
                let limits =
                    ActionInputLimits::new(self.coordinator.capacity().max_json_nodes, maximum)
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
                let mut wire_payload = 0usize;
                for (parameter, value) in logical.iter() {
                    let wire = ValueCodec::logical_to_wire_value(
                        value,
                        parameter.logical_data_type(),
                        parameter.wire_data_type(),
                        parameter.transform(),
                    )?;
                    // One conversion is bounded by its already admitted scalar source.
                    // Refuse aggregate variable ownership before retaining another value.
                    let bytes = match &wire {
                        NGValue::String(text) => text.len(),
                        NGValue::Binary(bytes) => bytes.len(),
                        _ => 0,
                    };
                    wire_payload = wire_payload
                        .checked_add(bytes)
                        .filter(|sum| *sum <= maximum)
                        .ok_or_else(|| {
                            NGError::ResourceExhausted("Resolved control wire payload bytes".into())
                        })?;
                    wire_values.push(wire);
                }
                let evidence_slots = Layout::array::<ParameterSnapshot<'_>>(logical.len())
                    .map_err(|_| NGError::DataAdmission)?
                    .size();
                let _evidence_credit = receiving
                    .budget()
                    .reserve(evidence_slots)
                    .ok_or(NGError::DataAdmission)?;
                let mut evidence = Vec::new();
                evidence
                    .try_reserve_exact(logical.len())
                    .map_err(|_| NGError::DataAdmission)?;
                if evidence.capacity() != logical.len() {
                    return Err(NGError::DataAdmission);
                }
                evidence.extend(logical.iter().zip(&wire_values).map(
                    |((parameter, value), wire)| ParameterSnapshot {
                        key: parameter.key(),
                        logical_type: value.data_type(),
                        logical_value: value,
                        wire_type: wire.data_type(),
                        wire_value: wire,
                    },
                ));
                let snapshot = TargetSnapshot::receive(
                    ControlJson::Action(&ActionSnapshot {
                        action_id: action.id(),
                        device_id,
                        action_name: action.name(),
                        command: action.command(),
                        parameters: &evidence,
                    }),
                    self.coordinator.capacity().max_request_bytes,
                    receiving,
                )?;
                drop(evidence);
                let parameters = logical
                    .apply_wire(&mut wire_values)
                    .map_err(|error| driver_error(error, receiving))?;
                Ok((Invocation::Action { action, parameters }, snapshot))
            }
        }
    }

    fn resolve_point_invocation(
        &self,
        point_id: i32,
        value: &ControlValue,
        device_id: i32,
        receiving: &Shared<DataLease>,
    ) -> NGResult<(Invocation, TargetSnapshot)> {
        let (meta, point) = self
            .southward
            .get_point_entry(point_id)
            .filter(|(meta, _)| meta.device_id == device_id)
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
            )
            .map_err(|_| NGError::DataAdmission)?
            .ok_or_else(|| {
                NGError::ConfigurationError("Value cannot be represented by the point type".into())
            })?,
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
        let snapshot = TargetSnapshot::receive(
            ControlJson::Point(&PointSnapshot {
                point_id,
                device_id,
                point_key: &meta.point_key,
                point_name: &meta.point_name,
                device_name: &meta.device_name,
                value_type: logical.value().data_type(),
                requested_value: logical.value(),
                wire_type: wire_value.data_type(),
                wire_value: &wire_value,
            }),
            self.coordinator.capacity().max_request_bytes,
            receiving,
        )?;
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
        id: Uuid,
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
        let point_id = operation
            .target_snapshot
            .get("pointId")
            .and_then(Value::as_i64)
            .and_then(|value| i32::try_from(value).ok());
        let current_observation = point_id
            .map(|point_id| {
                // Keep the original channel-generation guard and eligibility order.
                let Ok(binding_guard) = self.gates.lock_for(operation.channel_id).try_read_owned()
                else {
                    return Ok(None);
                };
                let Some(channel) = self.southward.get_channel(operation.channel_id) else {
                    return Ok(None);
                };
                let Some(expected_image) = operation
                    .target_snapshot
                    .get("driverArtifact")
                    .and_then(|artifact| artifact.get("checksum"))
                    .and_then(Value::as_str)
                else {
                    return Ok(None);
                };
                if channel.configuration_revision != operation.configuration_revision
                    || channel.registration.identity().checksum != expected_image
                {
                    return Ok(None);
                }
                let Some(meta) = self.southward.get_point_meta(point_id) else {
                    return Ok(None);
                };
                if meta.channel_id != operation.channel_id || meta.device_id != operation.device_id
                {
                    return Ok(None);
                }
                // Receive one complete sample from the latest immutable state version without locking.
                let observation =
                    self.southward
                        .receive_point(operation.device_id, point_id, receiving);
                drop(binding_guard);
                observation
            })
            .transpose()?
            .flatten();
        Ok(Some(ControlOperationDetails {
            can_cancel: operation.cancellation.is_none()
                && operation.deadline > Utc::now()
                && operation
                    .state
                    .permits_operator_cancel(operation.phase, operation.phase_mask)
                && operation.binding.supports_operator_cancellation()
                && self.coordinator.has_live_owner(id),
            operation,
            events,
            feedback,
            current_observation,
        }))
    }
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
    if point.min_value().is_none() && point.max_value().is_none() {
        return Ok(());
    }
    if matches!(
        value,
        NGValue::Int128(_) | NGValue::Int64(_) | NGValue::UInt64(_)
    ) {
        return Err(NGError::ConfigurationError(
            "Wide integer controls cannot use floating-point bounds".into(),
        ));
    }
    let number =
        f64::try_from(value).map_err(|error| NGError::ConfigurationError(error.to_string()))?;
    if point
        .min_value()
        .is_some_and(|min| !min.is_finite() || number < min)
        || point
            .max_value()
            .is_some_and(|max| !max.is_finite() || number > max)
    {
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
/// All three closed native producers retain serialized bytes through their actual parser consumer.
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
    fn decode(
        mut self,
        source: ControlJson<'_>,
        receiving: &Shared<DataLease>,
        output: &mut ByteLease,
    ) -> NGResult<Value> {
        let serialized = serde_json::to_writer(&mut self, &source);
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
                // Serialized bytes remain owned while the original from_slice
                // parser constructs its separately admitted Value graph.
                json_copy::parse_slice_into(receiving, &self.writer.bytes, output).map_err(
                    |error| match error {
                        CopyError::Capacity => NGError::DataAdmission,
                        CopyError::Json(error) => NGError::Json(error),
                    },
                )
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

#[cfg(test)]
fn bounded_json(value: &impl Serialize, maximum: u64) -> NGResult<Value> {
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

/// Order by the immutable native signature. Unknown names, missing required
/// fields and omissions before a supplied optional field are configuration errors.
fn method_arguments(
    binding: &MethodBinding,
    params: Option<&Value>,
    limit: usize,
    receiving: &DataLease,
) -> NGResult<Vec<MethodInput>> {
    let fields = match params {
        None => None,
        Some(Value::Object(values)) => Some(values),
        _ => {
            return Err(NGError::ConfigurationError(
                "Method arguments must be a named object".into(),
            ))
        }
    };
    let supplied = fields.map_or(0, |map| map.len());
    let declared = &binding.signature.inputs;
    if supplied > declared.len() || declared[supplied..].iter().any(|arg| !arg.optional) {
        return Err(NGError::ConfigurationError(
            "Method requires the declared arguments and permits only trailing omissions".into(),
        ));
    }
    let bytes = Layout::array::<MethodInput>(supplied)
        .map_err(|_| NGError::DataAdmission)?
        .size();
    receiving.grow(bytes)?;
    let mut arguments = Vec::new();
    arguments
        .try_reserve_exact(supplied)
        .map_err(|_| NGError::DataAdmission)?;
    let mut available = limit;
    for arg in &declared[..supplied] {
        let value = fields
            .and_then(|values| values.get(&arg.name))
            .ok_or_else(|| {
                NGError::ConfigurationError(format!("missing ordered method argument {}", arg.name))
            })?;
        let length = ng_gateway_sdk::ffi::wire::encoded_len(available, value)
            .map_err(|_| NGError::DataAdmission)?;
        available = available
            .checked_sub(length)
            .ok_or(NGError::DataAdmission)?;
        let _scratch = receiving
            .budget()
            .reserve(length.saturating_mul(2) + 128)
            .ok_or(NGError::DataAdmission)?;
        receiving.grow(arg.name.len() + length)?;
        arguments.push(MethodInput {
            key: arg.name.clone(),
            value: serde_json::value::to_raw_value(value)?,
        });
    }
    Ok(arguments)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MethodSnapshot<'a> {
    action_id: i32,
    device_id: i32,
    command: &'a str,
    binding: &'a MethodBinding,
    arguments: &'a [MethodInput],
}

/// Borrowed resolution evidence is admitted before JSON/native payload copies.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ParameterSnapshot<'a> {
    key: &'a str,
    logical_type: DataType,
    logical_value: &'a NGValue,
    wire_type: DataType,
    wire_value: &'a NGValue,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ActionSnapshot<'a> {
    action_id: i32,
    device_id: i32,
    action_name: &'a str,
    command: &'a str,
    parameters: &'a [ParameterSnapshot<'a>],
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PointSnapshot<'a> {
    point_id: i32,
    device_id: i32,
    point_key: &'a str,
    point_name: &'a str,
    device_name: &'a str,
    value_type: DataType,
    requested_value: &'a NGValue,
    wire_type: DataType,
    wire_value: &'a NGValue,
}

/// Borrow the request while encoding so budget checks precede copying variable payloads.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientIntent<'a> {
    expected_target: &'a ControlTargetExpectation,
    request: &'a ControlRequest,
    timeout_ms: Option<u64>,
    expected_configuration_revision: Option<String>,
}

impl<'a> ClientIntent<'a> {
    /// Receive only this exact client envelope with its original native byte/parser semantics.
    fn receive(
        request: &'a ControlRequest,
        caller: &'a ControlCaller,
        maximum: u64,
        receiving: &Shared<DataLease>,
    ) -> NGResult<BackingOwner<Value, ByteLease>> {
        let mut revision_work = ByteLease::new(receiving.budget().clone());
        if caller.expected_configuration_revision.is_some() {
            // u64::MAX has20 decimal digits; H20 covers native String growth.
            const DIGITS: usize = 20;
            if !revision_work.grow(DIGITS + (2 * DIGITS).max(8)) {
                return Err(NGError::DataAdmission);
            }
        }
        let intent = Self {
            request,
            timeout_ms: caller.timeout_ms,
            expected_target: &caller.expected_target,
            expected_configuration_revision: caller
                .expected_configuration_revision
                .map(|revision| revision.to_string()),
        };
        let capacity = intent
            .expected_configuration_revision
            .as_ref()
            .map_or(0, String::capacity);
        if !revision_work.shrink_to(capacity) {
            drop(intent);
            return Err(NGError::DataAdmission);
        }
        let mut output = ByteLease::new(receiving.budget().clone());
        let bytes = ControlJsonBytes::new(receiving.budget(), usize::try_from(maximum)?)?;
        let result = bytes
            .decode(ControlJson::Client(&intent), receiving, &mut output)
            .map(|value| BackingOwner::new(value, output));
        drop(intent);
        drop(revision_work);
        result
    }
}

#[cfg(test)]
impl ControlRuntime {
    /// Bind the existing cancellation behavior fixture to the actual typed HTTP boundary.
    pub(crate) async fn cancel_operation_fixture(
        &self,
        id: Uuid,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::tests::Fixture as TestsFixture, control::tests::Fixture, request_input_fixture,
    };
    use dashmap::DashMap;
    use ng_gateway_common::metrics::NGMetricsHub;
    use ng_gateway_domain::{
        domain::control_request::ControlTargetExpectation,
        settings::{ControlSettings, Southward},
    };
    use ng_gateway_models::control::phase::ControlSendPhase;
    use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
    use ng_gateway_sdk::{engineering, revocation};
    use sea_orm::ConnectionTrait;
    use std::{error::Error, io::Result as StdResult};
    use tempfile::TempDir;
    use tokio::{runtime::Handle, sync::oneshot};

    #[test]
    fn typed_binary_intent_keeps_its_projection_and_original_json_quota() -> NGResult<()> {
        let expected_target = ControlTargetExpectation::default();
        let oversized = ControlRequest::PointWrite {
            point_id: 33,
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
            point_id: 33,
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
    fn borrowed_snapshot_keeps_projection_and_denies_logical_wire_expansion() -> NGResult<()> {
        let logical = NGValue::String(Arc::from("\0中文"));
        let wire = logical.clone();
        let parameters = [ParameterSnapshot {
            key: "text",
            logical_type: logical.data_type(),
            logical_value: &logical,
            wire_type: wire.data_type(),
            wire_value: &wire,
        }];
        let snapshot = ActionSnapshot {
            action_id: 7,
            device_id: 3,
            action_name: "Bounded action",
            command: "set",
            parameters: &parameters,
        };
        let expected = json!({"actionId":7,"deviceId":3,"actionName":"Bounded action",
            "command":"set","parameters":[{"key":"text","logicalType":logical.data_type(),
            "logicalValue":"\0中文","wireType":wire.data_type(),"wireValue":"\0中文"}]});
        let exact = u64::try_from(serde_json::to_vec(&expected)?.len())?;
        assert_eq!(bounded_json(&snapshot, exact)?, expected);
        assert!(matches!(
            bounded_json(&snapshot, exact - 1),
            Err(NGError::ResourceExhausted(_))
        ));
        let expanded = NGValue::String(Arc::from("x".repeat(48 * 1024)));
        let parameters = [ParameterSnapshot {
            key: "text",
            logical_type: expanded.data_type(),
            logical_value: &expanded,
            wire_type: expanded.data_type(),
            wire_value: &expanded,
        }];
        let snapshot = ActionSnapshot {
            parameters: &parameters,
            ..snapshot
        };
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
            Arc::new(ChannelOperationGates::default()),
        );
        let request = |action_id| {
            request_input_fixture::input(&fixture.coordinator.original, || ControlRequest::Action {
                action_id,
                params: Value::Null,
            })
        };
        let present = request(41)?;
        assert_eq!(
            runtime
                .resolve_device(&present, present.storage_credit())
                .await?,
            7
        );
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
            Arc::new(ChannelOperationGates::default()),
        );
        let request = ControlRequest::PointWrite {
            point_id: 33,
            value: ControlValue::Json(json!(true)),
        };
        let mut launch = fixture.launch("one-slot", false, Duration::from_secs(5));
        launch.registration.client_request = bounded_json(
            &ClientIntent {
                request: &request,
                timeout_ms: Some(5000),
                expected_configuration_revision: None,
                expected_target: &ControlTargetExpectation::default(),
            },
            65536,
        )?;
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
            user: None,
            principal: "app:1".into(),
            scope: "test".into(),
            idempotency_key: "one-slot".into(),
            timeout_ms: Some(5000),
            expected_configuration_revision: None,
            expected_target: ControlTargetExpectation::default(),
            received_at: Instant::now(),
        };
        let duplicate = runtime
            .submit_resolved(request, caller, None, duplicate_receiving)
            .await?;
        assert_eq!(duplicate.operation_id, operation.operation_id);
        let status_receiving =
            DataLease::from(ByteLease::new(fixture.coordinator.original.clone()));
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
}

#[cfg(test)]
#[path = "../../tests/unit/control_runtime/replay_input.rs"]
mod replay_input_tests;

#[cfg(test)]
#[path = "../../tests/unit/control_runtime/resolution.rs"]
mod resolution_tests;

#[cfg(test)]
#[path = "../../tests/unit/control_runtime/finite_error.rs"]
mod finite_error_tests;
