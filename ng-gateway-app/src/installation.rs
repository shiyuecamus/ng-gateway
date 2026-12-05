//! Explicit installation command for an empty Gateway database.

use crate::build;
use ng_gateway_domain::{
    error::NGResult,
    lifecycle::{host_build::HostBuildFingerprint, installation::DatabaseOpen},
    settings::Settings,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::execution::{ProcessMemory, RuntimeContext};

/// Install the schema under an exclusive file lock, without starting the network or plugins.
pub async fn initialize_empty(
    settings: &Settings,
    execution: &RuntimeContext,
    build: HostBuildFingerprint,
    memory: ProcessMemory,
) -> NGResult<()> {
    execution.ensure_current()?;
    build::prepare_runtime(settings)?;
    let installed = SqliteRepository::open(
        &settings.db.sqlite,
        memory,
        DatabaseOpen::InitializeEmpty(build),
    )
    .await?;
    installed.close().await
}
