//! Own and supervise one admitted Gateway process.

use ng_gateway_models::lifecycle::{ShutdownReport, TaskExit, TaskSpec};
pub mod deadline;
mod notify;
pub(super) mod process;
pub(super) mod shutdown;

use crate::{
    application::deadline::ProcessDeadline,
    build::{self, ServiceState},
    context::AppContext,
};
use ng_gateway_domain::{
    error::{
        lifecycle::{ProcessFailure, ProcessStateError},
        NGError, NGResult,
    },
    lifecycle::{host_build::HostBuildFingerprint, tasks::ProcessTasks},
    settings::Settings,
};
use ng_gateway_runtime::{
    allocation::Shared,
    execution::{ProcessMemory, RuntimeContext},
};
use process::{AppProcess, ProcessClaim, Signals};
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::Arc,
};

/// The unique lifecycle handle returned when the Gateway becomes ready.
#[must_use = "the application handle retains its supervisor"]
pub struct Application {
    process: Shared<AppProcess>,
}

/// Final process facts plus the original typed lifecycle failure, if any.
pub struct ApplicationExit {
    /// Runtime-independent role, original deadline and confirmed task totals.
    pub report: ShutdownReport,
    outcome: Result<(), ProcessFailure>,
    tasks: ProcessTasks,
}

impl ApplicationExit {
    /// Visit every retained fault and the last confirmed outcome of each process role.
    pub fn inspect_tasks(&self, visit: impl FnMut(TaskSpec, Option<TaskExit>)) -> StdResult<()> {
        self.tasks.registry.inspect(visit)
    }

    /// Return the original startup or shutdown cause.
    pub fn into_result(self) -> NGResult<()> {
        self.outcome.map_err(NGError::from)
    }
}

impl Application {
    /// Activate the installed services under the caller's admitted runtime.
    pub async fn start(
        settings: Settings,
        execution: RuntimeContext,
        host_build: HostBuildFingerprint,
        deadline: Arc<ProcessDeadline>,
        memory: ProcessMemory,
    ) -> NGResult<Self> {
        execution.ensure_current().map_err(|error| {
            if error.kind() == StdErrorKind::NotConnected {
                ProcessStateError::StartupRuntime
            } else {
                ProcessStateError::AdmissionOwnerMismatch
            }
        })?;
        if !execution
            .allocation_budget()
            .is_same_domain(memory.runtime())
            || memory.usage().1 != settings.general.runtime.managed_bytes
            || execution.allocation_budget().limit() != settings.general.runtime.storage_bytes
        {
            return Err(ProcessStateError::AdmissionOwnerMismatch.into());
        }
        let claim = ProcessClaim::acquire()?;
        let context = ServiceState::new(settings, memory)?;
        build::prepare_runtime(context.settings())?;
        let signals = Signals::new()?;
        let owner = AppProcess::new(context, execution, deadline, claim)?.admit()?;
        AppProcess::activate(&owner, signals, host_build).await?;
        Ok(Self { process: owner })
    }

    /// Borrow ready-only status from the original owner.
    pub fn context(&self) -> NGResult<AppContext<'_>> {
        if !self.process.is_ready() {
            return Err(NGError::ServiceUnavailable);
        }
        Ok(AppContext::new(&self.process))
    }

    /// Request shutdown once and join the retained supervisor.
    pub async fn stop(&self) -> NGResult<ApplicationExit> {
        self.process.request_stop();
        self.wait_for_exit().await
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        self.process.request_stop();
    }
}
