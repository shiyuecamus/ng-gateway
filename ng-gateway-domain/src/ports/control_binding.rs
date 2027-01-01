//! Authority and route operations on the installed control binding store.

use crate::{
    domain::control::{
        ControlAuthority, ControlCapacity, ControlRouteBinding, ControlRouteProposal,
        ControlVerification,
    },
    error::NGResult,
    web::input::InputRetention,
};
use async_trait::async_trait;
use ng_gateway_models::{
    control::binding::PhysicalAuthorityId,
    identity::{AuthorityRevision, BindingRevision, DeviceId},
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};

/// Read the existing control bindings and attach their backing to the original receipt.
#[async_trait]
pub trait ControlBindingReader: Send + Sync {
    /// Read one physical authority if it exists.
    async fn read_authority(
        &self,
        id: PhysicalAuthorityId,
        retention: &InputRetention,
    ) -> NGResult<Option<ControlAuthority>>;

    /// Read the current route bound to this device, or its explicit absence.
    async fn read_route(
        &self,
        device_id: DeviceId,
        retention: &InputRetention,
    ) -> NGResult<Option<ControlRouteBinding>>;
}

/// Persist authorized authority changes and resolve routes for a retained control request.
#[async_trait]
pub trait ControlAuthorityStore: Send + Sync {
    /// Create an unverified authority with its authenticated engineering principal.
    async fn create(
        &self,
        id: PhysicalAuthorityId,
        label: String,
        principal: &str,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlAuthority>;

    /// Verify the displayed authority revision using the submitted evidence.
    async fn verify(
        &self,
        id: PhysicalAuthorityId,
        revision: AuthorityRevision,
        verification: ControlVerification,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlAuthority>;

    /// Revoke verification on the displayed revision while retaining its identity.
    async fn invalidate(
        &self,
        id: PhysicalAuthorityId,
        revision: AuthorityRevision,
        verification: ControlVerification,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlAuthority>;

    /// Persist the proposed route and its original principal and reason.
    async fn propose_route(
        &self,
        proposal: ControlRouteProposal,
        principal: &str,
        reason: &str,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlRouteBinding>;

    /// Verify a route against its proposed revision and current configuration.
    async fn verify_route(
        &self,
        device_id: DeviceId,
        revision: BindingRevision,
        verification: ControlVerification,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlRouteBinding>;

    /// Read a route while retaining its backing separately from the admission receipt.
    async fn retained_route(
        &self,
        device_id: DeviceId,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Option<BackingOwner<ControlRouteBinding, ByteLease>>>;

    /// Require a whole-authority claim when physical routes span distinct drivers.
    async fn requires_whole_authority(
        &self,
        id: PhysicalAuthorityId,
        receiving: &Shared<DataLease>,
    ) -> NGResult<bool>;
}
