//! Read-only access to the original application while it accepts work.

use crate::application::process::AppProcess;
use ng_gateway_domain::{error::NGResult, ports::metrics::MetricsSource};
use std::sync::Arc;

/// A read-only view borrowed from the application that owns its lifetime.
pub struct AppContext<'application> {
    process: &'application AppProcess,
}

impl<'application> AppContext<'application> {
    pub(super) fn new(process: &'application AppProcess) -> Self {
        Self { process }
    }

    /// Observe the original readiness and shutdown fence.
    pub fn is_ready(&self) -> bool {
        self.process.is_ready()
    }

    /// Obtain the installed metrics reader while the application remains ready.
    pub async fn metrics(&self) -> NGResult<Arc<dyn MetricsSource>> {
        self.process.metrics().await
    }
}
