//! Admission of process-level component owners into the application supervisor.

use crate::error::{NGError, NGResult};
use ng_gateway_models::lifecycle::{
    FaultScope, StartupStage, TaskCancellation, TaskInstanceKey, TaskLifetime, TaskOwner, TaskRole,
    TaskSpec,
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::Shared,
    cancellation::Cancellation,
    supervision::{TaskRegistry, TaskTicket},
};
use std::future::Future;
use tokio::runtime::Handle;
use uuid::Uuid;

/// A process owns exactly one supervised generation of each installed root component.
#[derive(Clone)]
pub struct ProcessTasks {
    pub registry: Shared<TaskRegistry<NGError>>,
    id: Uuid,
}

impl ProcessTasks {
    /// Simultaneously running registry residents installed by the Gateway composition root.
    pub(crate) const REQUIRED_RESIDENTS: [TaskRole; 4] = [
        TaskRole::LogOverrideExpiry,
        TaskRole::TelemetryForwarder,
        TaskRole::NorthwardIngress,
        TaskRole::HttpServer,
    ];

    /// Allocate root owner slots before any component receives its execution capability.
    pub fn new(
        budget: &ByteBudget,
        runtime: Handle,
        id: Uuid,
        capacity: usize,
        failure: Cancellation,
    ) -> NGResult<Self> {
        let registry = TaskRegistry::new(budget, runtime, capacity, failure)?;
        Ok(Self {
            registry: Shared::try_new(budget, || registry)?,
            id,
        })
    }

    /// Fixed process owners may return successfully after their component requests retirement.
    pub fn resident<F>(
        &self,
        role: TaskRole,
        installed_at: StartupStage,
        make: impl FnOnce() -> F,
    ) -> NGResult<TaskTicket<NGError>>
    where
        F: Future<Output = NGResult<()>> + Send + 'static,
    {
        Ok(self.registry.register(
            TaskSpec {
                installed_at,
                key: TaskInstanceKey {
                    owner: TaskOwner::Process(self.id),
                    role,
                    generation: 1,
                },
                lifetime: TaskLifetime::Resident,
                fault_scope: FaultScope::Process,
                cancellation: TaskCancellation::JoinOnly,
            },
            make,
        )?)
    }
}
