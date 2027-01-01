//! Authenticated control operations use the original routing and execution owner.

use crate::{
    authentication::AuthenticatedPrincipal,
    domain::{
        control::{ControlAuthority, ControlOperation, ControlRouteBinding},
        control_request::{
            CancelControlRequest, ControlCaller, ControlOperationDetails, ControlRequest,
            ControlServiceStatus, CreateControlAuthority, ProposeControlRoute,
            ReconcileControlRequest, VerifyControlAuthority,
        },
    },
    error::NGResult,
    web::input::RequestInput,
};
use async_trait::async_trait;
use ng_gateway_models::{
    control::binding::PhysicalAuthorityId,
    identity::{BusinessKey, DeviceId, OperationId},
};

/// Submit, observe and reconcile live control work under explicit authority.
#[async_trait]
pub trait ControlOperations: Send + Sync + 'static {
    /// Receive control admission diagnostics independently of driver connectivity.
    fn control_status(
        &self,
        input: RequestInput<()>,
    ) -> RequestInput<NGResult<ControlServiceStatus>>;

    /// Register authenticated intent and return its durable operation identity.
    async fn submit_control(
        &self,
        input: RequestInput<(ControlRequest, ControlCaller)>,
    ) -> RequestInput<NGResult<ControlOperation>>;

    /// Read protocol evidence separately from current field observations.
    async fn control_operation(
        &self,
        input: RequestInput<OperationId>,
    ) -> RequestInput<NGResult<Option<ControlOperationDetails>>>;

    /// Request cancellation on the original retained human control, without a new route lookup.
    async fn cancel_control_operation(
        &self,
        id: OperationId,
        request: RequestInput<CancelControlRequest>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlOperation>>;

    /// Recover this authenticated caller's control registration after a lost response.
    async fn find_control_operation(
        &self,
        input: RequestInput<(String, BusinessKey)>,
    ) -> RequestInput<NGResult<Option<ControlOperationDetails>>>;

    /// Explicit operator verification preserves the original unknown result in history.
    async fn reconcile_control(
        &self,
        id: OperationId,
        request: RequestInput<ReconcileControlRequest>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlOperation>>;

    /// Create a physical authority in the retained authenticated control mutation owner.
    async fn create_control_authority(
        &self,
        request: RequestInput<CreateControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlAuthority>>;

    /// Verify exactly the displayed physical-authority revision.
    async fn verify_control_authority(
        &self,
        id: PhysicalAuthorityId,
        request: RequestInput<VerifyControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlAuthority>>;

    /// Invalidate the displayed authority revision without granting a new physical operation.
    async fn invalidate_control_authority(
        &self,
        id: PhysicalAuthorityId,
        request: RequestInput<VerifyControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlAuthority>>;

    /// Publish a bounded route proposal under the original operator request.
    async fn propose_control_route(
        &self,
        id: DeviceId,
        request: RequestInput<ProposeControlRoute>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlRouteBinding>>;

    /// Verify the exact route revision through the same real mutation owner.
    async fn verify_control_route(
        &self,
        id: DeviceId,
        request: RequestInput<VerifyControlAuthority>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<ControlRouteBinding>>;
}
