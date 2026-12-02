//! Startup registration of a complete native artifact discovery.

use crate::{
    domain::{control::ControlCapacity, driver::NewDriver, plugin::NewPlugin},
    error::NGResult,
};
use async_trait::async_trait;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};

/// All driver and northward plugin definitions discovered before the database write begins.
pub struct DiscoveredArtifacts {
    /// Native southward driver definitions.
    pub drivers: Vec<NewDriver>,
    /// Native northward plugin definitions.
    pub plugins: Vec<NewPlugin>,
}

/// Publish startup definitions on the already installed catalogue.
#[async_trait]
pub trait BuiltinArtifactStore: Send + Sync {
    /// Commit both artifact families and their protected dependencies in the original transaction.
    async fn synchronize(
        &self,
        discovered: DiscoveredArtifacts,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<()>;
}
