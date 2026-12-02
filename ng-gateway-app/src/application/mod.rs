//! Own and supervise one admitted Gateway process.

pub(super) mod process;
pub(super) mod shutdown;

use crate::{build, context::AppContext};
use ng_gateway_domain::{
    error::{
        lifecycle::{ProcessFailure, ProcessStateError},
        NGError, NGResult,
    },
    lifecycle::host_build::HostBuildFingerprint,
    settings::Settings,
};
use ng_gateway_runtime::{
    admission::task::TaskInstanceKey, allocation::Shared, execution::RuntimeContext,
};
use process::{AppProcess, Signals};
use std::time::Instant;

/// The unique lifecycle handle returned when the Gateway becomes ready.
#[must_use = "the application handle retains its supervisor"]
pub struct Application {
    process: Shared<AppProcess>,
}

/// Terminal shutdown result tied to its original supervisor and deadline.
pub struct ShutdownReport {
    /// Identity of the supervisor originally registered for this application.
    pub supervisor: TaskInstanceKey,
    /// Absolute deadline captured at the first stop signal.
    pub deadline: Instant,
    outcome: Result<(), ProcessFailure>,
}

impl ShutdownReport {
    /// Return the retained terminal result and its original failure cause.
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
    ) -> NGResult<Self> {
        execution.ensure_current().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotConnected {
                ProcessStateError::StartupRuntime
            } else {
                ProcessStateError::AdmissionOwnerMismatch
            }
        })?;
        if execution.allocation_budget().limit() != settings.general.runtime.storage_bytes {
            return Err(ProcessStateError::AdmissionOwnerMismatch.into());
        }
        AppProcess::claim()?;
        let context = build::ServiceState::new(settings, execution.allocation_budget())?;
        build::prepare_runtime(context.settings())?;
        let signals = Signals::new()?;
        let owner = AppProcess::new(context, execution)?.admit()?;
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
    pub async fn stop(&self) -> NGResult<ShutdownReport> {
        self.process.request_stop();
        self.wait_for_exit().await
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        self.process.request_stop();
    }
}
