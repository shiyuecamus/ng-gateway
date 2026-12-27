//! Retain the real image, generation and operation IDs for one commissioning session.

pub(crate) mod page;

use self::page::Page;
use super::{
    loader::SouthwardRegistration, native_driver::RuntimeDriver, native_models::factory_error,
    NGSouthwardManager,
};
use crate::native_operation::{ComponentBackend, OperationScope};
use ng_gateway_domain::{
    domain::commissioning::{invalid, task::Driver},
    error::{engineering::EngineeringError, NGError, NGResult},
};
use ng_gateway_models::commissioning::{Problem, Protocol};
use ng_gateway_native::{
    factory::{CommissioningCall, NativeFactory},
    operation::{NativeObject, NativeOperation, OperationOutcome},
    revocation::RevocationProvider,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::{
    ffi::abi::{
        NgOperationKey, NG_STATUS_CANCELLED, NG_STATUS_CAPABILITY_UNSUPPORTED,
        NG_STATUS_CONFIGURATION, NG_STATUS_EXPIRED, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    ingress::{IngressGeneration, SampleIngress},
    southward::commissioning::{Command, Features, Setup},
};
use std::{sync::Arc, time::Instant};
use tokio::time;
use tokio_util::sync::CancellationToken;

/// A live observation is fenced by both the native instance and its actual
/// connection generation. A temporary job gets its own never-reused scope.
enum Binding {
    Isolated(OperationScope),
    Installed {
        channel_id: i32,
        revision: u64,
        driver: RuntimeDriver,
        generation: IngressGeneration,
    },
}

/// A checked immutable issuer and the exact input scope that it accepted.
pub(crate) struct Issuer {
    registration: Arc<SouthwardRegistration>,
    manager: Arc<NGSouthwardManager>,
    driver_id: i32,
    binding: Binding,
    features: Features,
    admission: page::Admission,
}

/// A native reference is held until Close and any outstanding callbacks actually return.
pub(crate) struct Session {
    issuer: Issuer,
    object: Shared<NativeObject>,
    _floor: Option<Shared<RevocationProvider>>,
    budget: ByteBudget,
    response_bytes: usize,
    maximum_entries: usize,
}

impl Issuer {
    /// Resolve only the loaded driver for this protocol; desired metadata alone never suffices.
    pub(crate) fn bind(
        manager: Arc<NGSouthwardManager>,
        driver_id: i32,
        protocol: Protocol,
        setup: &Setup,
    ) -> NGResult<Self> {
        let registration = manager
            .southward_registry
            .get(&driver_id)
            .map(|row| Arc::clone(row.value()))
            .ok_or_else(|| invalid("selected driver is not installed"))?;
        if registration.identity().driver_type != protocol.as_str() {
            return Err(invalid("protocol and installed driver differ"));
        }
        let features = registration.discovery()?;
        let binding = match setup {
            Setup::Live(scope) if features.contains(Features::OBSERVE) => {
                let installed = manager
                    .runtime
                    .index
                    .channels
                    .get(&scope.channel_id)
                    .map(|row| row.value().clone())
                    .ok_or_else(|| invalid("no existing association to observe"))?;
                if !Arc::ptr_eq(&registration, &installed.registration)
                    || installed.configuration_revision != scope.revision
                    || !installed.state.phase.is_connected()
                {
                    return Err(NGError::ConfigurationConflict(
                        "the installed observation target has changed".into(),
                    ));
                }
                let generation = installed
                    .ingress
                    .generation()
                    .map_err(|_| NGError::ServiceUnavailable)?;
                Binding::Installed {
                    channel_id: scope.channel_id,
                    revision: scope.revision,
                    driver: installed.driver.clone(),
                    generation,
                }
            }
            Setup::Isolated(target)
                if target.protocol == protocol && features.contains(Features::CONNECT) =>
            {
                Binding::Isolated(OperationScope::new()?)
            }
            _ => return Err(invalid("driver does not support this commissioning task")),
        };
        Ok(Self {
            manager,
            driver_id,
            registration,
            binding,
            features,
            // The approved service determines which facts a response may claim.
            // UA and MMS discovery are limited to directory metadata.
            admission: match (setup, protocol) {
                (Setup::Live(_), _) | (Setup::Isolated(_), Protocol::Iec104) => {
                    page::Admission::Monitor(protocol)
                }
                (Setup::Isolated(_), Protocol::OpcUa | Protocol::Iec61850) => {
                    page::Admission::Directory
                }
            },
        })
    }

    /// Reject a reloaded image, a replaced driver or a new session on the same instance.
    fn check(&self) -> NGResult<()> {
        if !self
            .manager
            .southward_registry
            .get(&self.driver_id)
            .is_some_and(|registration| Arc::ptr_eq(registration.value(), &self.registration))
        {
            return Err(NGError::ConfigurationConflict(
                "the engineering driver was replaced".into(),
            ));
        }
        if let Binding::Installed {
            channel_id,
            revision,
            driver,
            generation,
        } = &self.binding
        {
            let active = self
                .manager
                .runtime
                .index
                .channels
                .get(channel_id)
                .map(|row| row.value().clone())
                .ok_or(NGError::ServiceUnavailable)?;
            if active.configuration_revision != *revision
                || !driver.same_instance(&active.driver)
                || active.ingress.generation().ok().as_ref() != Some(generation)
                || !active.state.phase.is_connected()
            {
                return Err(NGError::ConfigurationConflict(
                    "the observed production association changed".into(),
                ));
            }
        }
        Ok(())
    }

    fn factory(&self) -> NGResult<&NativeFactory> {
        match self.registration.factory.backend() {
            ComponentBackend::Native(registered) => Ok(&registered.factory),
            ComponentBackend::Fixture(_) => Err(NGError::ServiceUnavailable),
        }
    }

    fn key(&self) -> NGResult<NgOperationKey> {
        match &self.binding {
            Binding::Isolated(scope) => scope.key(),
            Binding::Installed { driver, .. } => match driver.backend() {
                ComponentBackend::Native(active) => {
                    active.key().map_err(|_| NGError::ServiceUnavailable)
                }
                ComponentBackend::Fixture(_) => Err(NGError::ServiceUnavailable),
            },
        }
    }

    /// No network request is legal until the host has accepted the dormant handle.
    pub(crate) async fn prepare(
        self,
        setup: &Setup,
        budget: ByteBudget,
        response_bytes: usize,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> NGResult<Session> {
        self.check()?;
        let installed = if let Binding::Installed { driver, .. } = &self.binding {
            match driver.backend() {
                ComponentBackend::Native(active) => Some(active.object.clone()),
                ComponentBackend::Fixture(_) => return Err(NGError::ServiceUnavailable),
            }
        } else {
            None
        };
        let revocations = if matches!(setup,Setup::Isolated(target) if target.protocol==Protocol::Iec61850 && target.config.pointer("/transport/kind").and_then(serde_json::Value::as_str)==Some("tls"))
        {
            let floor = RevocationProvider::new(
                &budget,
                self.manager.host_runtime.clone(),
                Arc::clone(&self.manager.runtime.revocations),
            )?;
            Some(Shared::try_new(&budget, || floor)?)
        } else {
            None
        };
        let key = self.key()?;
        let op = self
            .factory()?
            .start_commissioning(
                key,
                CommissioningCall::Prepare {
                    setup,
                    installed,
                    revocations: revocations.clone(),
                },
                deadline,
                &budget,
                response_bytes,
            )
            .map_err(factory_error)?;
        let result = receive(op, key, deadline, cancel).await?;
        self.check()?;
        let object = result.object.ok_or(NGError::ServiceUnavailable)?;
        Ok(Session {
            issuer: self,
            _floor: revocations,
            object,
            budget,
            response_bytes,
            maximum_entries: match setup {
                Setup::Live(scope) => scope.limits.page as usize,
                Setup::Isolated(target) => target.limits.page as usize,
            },
        })
    }
}

impl Session {
    /// Verify the actual installation while idle and before another command.
    pub(crate) fn check(&self) -> NGResult<()> {
        self.issuer.check()
    }

    /// Only offer operations that this precise driver implements.
    pub(crate) fn features(&self) -> Features {
        self.issuer.features
    }

    /// Resolve the actual loaded artifact and temporary association, independently of web data.
    pub(crate) fn mms_identity(&self) -> NGResult<([u8; 32], u64)> {
        let Binding::Isolated(scope) = &self.issuer.binding else {
            return Err(invalid("MMS capture requires an isolated association"));
        };
        self.check()?;
        let identity = self.issuer.registration.identity();
        if identity.driver_type != "iec61850" || !self.features().contains(Features::MMS) {
            return Err(invalid("driver cannot capture MMS"));
        }
        let driver = identity
            .checksum
            .parse::<ng_gateway_sdk::engineering::AssetDigest>()
            .map_err(|_| EngineeringError::Integrity("invalid driver checksum"))?;
        Ok((driver.into(), scope.generation().get()))
    }

    /// Perform one native call. Cleanup uses the original handle even after revocation.
    pub(crate) async fn execute(
        &self,
        command: Command,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> NGResult<Page> {
        let cleanup = matches!(command, Command::Close | Command::Stop);
        let mms = matches!(command, Command::Mms { .. });
        let limit = if mms {
            self.mms_identity()?;
            2 * 1024 * 1024 + 4096
        } else {
            self.response_bytes
        };
        if !cleanup {
            self.check()?;
        }
        let key = self.issuer.key()?;
        let operation = self
            .issuer
            .factory()?
            .start_commissioning(
                key,
                CommissioningCall::Execute {
                    session: self.object.clone(),
                    command: &command,
                },
                deadline,
                &self.budget,
                limit,
            )
            .map_err(factory_error)?;
        let result = receive(operation, key, deadline, cancel).await?;
        if !cleanup {
            self.check()?;
        }
        let bytes = result
            .detail
            .ok_or(EngineeringError::Integrity("missing commissioning reply"))?;
        if bytes.len() > limit {
            return Err(EngineeringError::Capacity("native commissioning response").into());
        }
        Page::receive(
            bytes,
            &command,
            self.maximum_entries,
            self.issuer.admission,
            &self.budget,
        )
    }
}

/// Cancellation is a request to the issuer. The original task remains responsible for
/// waiting on completion so a disconnected browser cannot free a still-active slot.
async fn receive(
    op: NativeOperation,
    key: NgOperationKey,
    deadline: Instant,
    cancel: &CancellationToken,
) -> NGResult<OperationOutcome> {
    let result = tokio::select! {
        biased;
        _=cancel.cancelled()=>None,
        _=time::sleep_until(deadline.into())=>None,
        result=op.outcome()=>Some(result),
    };
    let Some(result) = result else {
        let cancellation = op.cancel(key);
        let _retired = op.outcome().await;
        cancellation.map_err(factory_error)?;
        return Err(if cancel.is_cancelled() {
            EngineeringError::Stopping
        } else {
            EngineeringError::Deadline
        }
        .into());
    };
    if result.detail_admission_failed {
        return Err(EngineeringError::Capacity("native commissioning result").into());
    }
    match result.status {
        NG_STATUS_OK => Ok(result),
        NG_STATUS_EXPIRED => Err(EngineeringError::Deadline.into()),
        NG_STATUS_CANCELLED | NG_STATUS_RESOURCE_RETIRED => Err(NGError::ServiceUnavailable),
        NG_STATUS_CAPABILITY_UNSUPPORTED => Err(invalid(
            "this operation is unavailable in the selected session",
        )),
        NG_STATUS_RESOURCE_LIMIT => {
            Err(EngineeringError::Capacity("native commissioning operation").into())
        }
        NG_STATUS_CONFIGURATION => {
            let problem = result
                .detail
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|name| name.parse::<Problem>().ok());
            Err(problem.map_or_else(
                || invalid("driver rejected the target or command fields"),
                |problem| EngineeringError::Discovery(problem).into(),
            ))
        }
        status => Err(NGError::DriverError(format!(
            "commissioning operation failed with native status {status}"
        ))),
    }
}

impl SouthwardRegistration {
    /// Pure capability lookup on the verified factory. It cannot start a protocol operation.
    pub(crate) fn discovery(&self) -> NGResult<Features> {
        match self.factory.backend() {
            ComponentBackend::Native(owner) => owner
                .factory
                .commissioning_features()
                .map_err(factory_error),
            ComponentBackend::Fixture(_) => Ok(Features::NONE),
        }
    }
}

impl NGSouthwardManager {
    /// Snapshot the registry before entering external library callbacks.
    pub(crate) fn commissioning_drivers(&self) -> NGResult<Vec<Driver>> {
        let mut installed = Vec::new();
        for entry in self.southward_registry.iter() {
            let Ok(protocol) = entry.identity().driver_type.parse::<Protocol>() else {
                continue;
            };
            if installed.len() >= 1024 {
                return Err(EngineeringError::Capacity("installed commissioning drivers").into());
            }
            installed.push((*entry.key(), protocol, Arc::clone(entry.value())));
        }
        installed.sort_unstable_by_key(|(id, _, _)| *id);
        let mut drivers = Vec::with_capacity(installed.len());
        for (id, protocol, registration) in installed {
            let features = registration.discovery()?;
            let has = |feature| features.contains(feature);
            drivers.push(Driver {
                id,
                protocol,
                name: registration.display_name.clone(),
                version: registration.identity().version.clone(),
                observe: has(Features::OBSERVE),
                isolated: has(Features::CONNECT),
                services: has(Features::SERVICES),
                browse: has(Features::DIRECTORY),
                interrogate: has(Features::INTERROGATE),
                mms: has(Features::MMS),
                methods: has(Features::METHODS),
            });
        }
        Ok(drivers)
    }
}
