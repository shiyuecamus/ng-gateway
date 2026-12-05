//! Driver registrations in the installed driver catalogue.

use crate::{
    domain::driver::{DriverArtifactIdentity, DriverInfo, NewDriver, StartupDriver},
    error::{NGResult, StorageResult},
    ports::artifact_publication::ArtifactPublication,
};
use async_trait::async_trait;
use ng_gateway_models::artifact_platform::{BinaryArch, BinaryOsType};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};

/// Installed driver and its independently retained native artifact identity.
pub struct DriverInstallation {
    /// Original decoded driver record, including its source and artifact path.
    pub record: BackingOwner<DriverInfo, ByteLease>,
    /// Verified identity used for comparison before native activation or control.
    pub identity: BackingOwner<DriverArtifactIdentity, ByteLease>,
}

/// Resolve a driver installation through the originally installed catalogue.
#[async_trait]
pub trait DriverArtifactReader: Send + Sync {
    /// Read the installed driver definitions for this host in stable id order.
    async fn startup(
        &self,
        os_type: BinaryOsType,
        os_arch: BinaryArch,
    ) -> StorageResult<Vec<StartupDriver>>;

    /// Read and validate one installed record in the caller's receiving domain.
    async fn driver_installation(
        &self,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Option<DriverInstallation>>;
}

/// Check and persist driver registrations through the original installed pool.
#[async_trait]
pub trait DriverRegistrationStore: ArtifactPublication {
    /// Recover the durable id of this exact published file after an inconclusive writer response.
    async fn registered_artifact(&self, path: &str, checksum: &str) -> StorageResult<Option<i32>>;
    /// Check the driver type and version before publishing its file.
    async fn has_version(&self, driver_type: &str, version: &str) -> StorageResult<bool>;

    /// Persist a published artifact and retain its complete row in the original receiving domain.
    async fn register(
        &self,
        driver: NewDriver,
        receiving: &Shared<DataLease>,
    ) -> NGResult<BackingOwner<DriverInfo, ByteLease>>;

    /// Commit removal under the original topology and physical-control guards.
    async fn remove(
        &self,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Option<BackingOwner<String, ByteLease>>>;
}
