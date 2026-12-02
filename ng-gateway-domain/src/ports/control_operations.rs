//! Authenticated control operations use the original routing and execution owner.

use crate::{authentication, domain, error::NGResult, web::input::RequestInput};
use async_trait::async_trait;

/// Submit, observe and reconcile live control work under explicit authority.
#[async_trait]
pub trait ControlOperations: Send + Sync + 'static {
    /// Receive control admission diagnostics independently of driver connectivity.
    fn control_status(
        &self,
        input: RequestInput<()>,
    ) -> RequestInput<NGResult<domain::control_request::ControlServiceStatus>>;

    /// Register authenticated intent and return its durable operation identity.
    async fn submit_control(
        &self,
        input: RequestInput<(
            domain::control_request::ControlRequest,
            domain::control_request::ControlCaller,
        )>,
    ) -> RequestInput<NGResult<domain::control::ControlOperation>>;

    /// Read protocol evidence separately from current field observations.
    async fn control_operation(
        &self,
        input: RequestInput<uuid::Uuid>,
    ) -> RequestInput<NGResult<Option<domain::control_request::ControlOperationDetails>>>;

    /// Request cancellation on the original retained human control, without a new route lookup.
    async fn cancel_control_operation(
        &self,
        id: uuid::Uuid,
        request: RequestInput<domain::control_request::CancelControlRequest>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlOperation>>;

    /// Recover this authenticated caller's control registration after a lost response.
    async fn find_control_operation(
        &self,
        input: RequestInput<(String, String)>,
    ) -> RequestInput<NGResult<Option<domain::control_request::ControlOperationDetails>>>;

    /// Explicit operator verification preserves the original unknown result in history.
    async fn reconcile_control(
        &self,
        id: uuid::Uuid,
        request: RequestInput<domain::control_request::ReconcileControlRequest>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlOperation>>;

    /// Create a physical authority in the retained authenticated control mutation owner.
    async fn create_control_authority(
        &self,
        request: RequestInput<domain::control_request::CreateControlAuthority>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlAuthority>>;

    /// Verify exactly the displayed physical-authority revision.
    async fn verify_control_authority(
        &self,
        id: ng_gateway_models::control::binding::PhysicalAuthorityId,
        request: RequestInput<domain::control_request::VerifyControlAuthority>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlAuthority>>;

    /// Invalidate the displayed authority revision without granting a new physical operation.
    async fn invalidate_control_authority(
        &self,
        id: ng_gateway_models::control::binding::PhysicalAuthorityId,
        request: RequestInput<domain::control_request::VerifyControlAuthority>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlAuthority>>;

    /// Publish a bounded route proposal under the original operator request.
    async fn propose_control_route(
        &self,
        id: i32,
        request: RequestInput<domain::control_request::ProposeControlRoute>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlRouteBinding>>;

    /// Verify the exact route revision through the same real mutation owner.
    async fn verify_control_route(
        &self,
        id: i32,
        request: RequestInput<domain::control_request::VerifyControlAuthority>,
        principal: authentication::AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<domain::control::ControlRouteBinding>>;
}
