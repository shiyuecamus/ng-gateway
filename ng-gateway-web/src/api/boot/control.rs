//! Authenticated operation evidence and explicit physical-authority engineering.

use crate::{
    extractors::{
        query::{self, Parameters},
        ValidatedPath, ValidatedQuery,
    },
    ingress::{ApiJsonLimits, RequestArrival, RequestJson},
};
use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_web::{
    http::{header, Method, StatusCode},
    web, CustomizeResponder, HttpMessage, HttpRequest, Responder,
};
use chrono::{DateTime, Utc};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, NGError, NGResult, WebResult};
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, Permission},
    domain::{
        control::{ControlAuthority, ControlOperation, ControlRouteBinding},
        control_request::{
            CancelControlRequest, ControlCaller, ControlCapabilities, ControlIdentityQuery,
            ControlOperationDetails, ControlOperationPage, ControlServiceStatus,
            CreateControlAuthority, ProposeControlRoute, ReconcileControlRequest,
            VerifyControlAuthority,
        },
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::{input::RequestInput, WebResponse},
    PermChecker,
};
use ng_gateway_repository::{
    control_authority::ControlAuthorityRepository,
    control_operation::{ControlOperationRepository, ControlOperationSearch},
    get_db_connection,
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::BackingOwner,
};
use ng_gateway_sdk::{
    control_binding::PhysicalAuthorityId, control_operation::ControlOperationState,
};
use serde::Deserialize;
use std::{io, mem::size_of, sync::Arc};
use uuid::Uuid;
use validator::{Validate, ValidationErrors};

pub(super) const ROUTER_PREFIX: &str = "/control";

/// Receive the two submit responses without detaching native diagnostics from their input.
pub(super) fn submit_response(
    input: RequestInput<NGResult<ControlOperation>>,
) -> RequestInput<WebResult<WebResponse<ControlOperation>>> {
    let context = input.context();
    input.map(|result| {
        result.map(WebResponse::ok).map_err(|error| match error {
            NGError::Json(error) => context
                .storage_credit()
                .format(format_args!("{error}"))
                .map(WebError::InternalError)
                .unwrap_or(WebError::TooManyRequests),
            NGError::Timeout(duration) => context
                .storage_credit()
                .format(format_args!("Timeout: {} ms", duration.as_millis()))
                .map(WebError::BadRequest)
                .unwrap_or(WebError::TooManyRequests),
            other => WebError::from(other),
        })
    })
}

pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig, limits: ApiJsonLimits) {
    cfg.app_data(limits.control)
        .route("/capabilities", web::get().to(capabilities))
        .route("/status", web::get().to(status))
        .route("/operations", web::get().to(list_operations))
        .route("/operations/by-key", web::get().to(find_by_key))
        .route("/operations/{id}", web::get().to(details))
        .route("/operations/{id}/cancel", web::post().to(cancel))
        .route("/operations/{id}/reconcile", web::post().to(reconcile))
        .route("/authorities", web::post().to(create_authority))
        .route("/authorities/{id}", web::get().to(authority))
        .route("/authorities/{id}/verify", web::post().to(verify_authority))
        .route(
            "/authorities/{id}/invalidate",
            web::post().to(invalidate_authority),
        )
        .route("/routes/{device_id}", web::get().to(route))
        .route("/routes/{device_id}", web::put().to(propose_route))
        .route("/routes/{device_id}/verify", web::post().to(verify_route));
}

pub(crate) async fn init_rbac_rules(
    prefix: &str,
    checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    checker
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/operations/{{id}}/cancel"),
            super::point::execution_rule()?,
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/operations"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_scope("control:read")?)
                .or(super::point::execution_rule()?)
                .or(super::action::execution_rule()?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/operations/by-key"),
            super::point::execution_rule()?
                .or(super::action::execution_rule()?)
                .or(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?)
                .or(has_scope("control:read")?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/status"),
            super::point::execution_rule()?
                .or(super::action::execution_rule()?)
                .or(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?)
                .or(has_scope("control:read")?)
                .or(has_scope("control:engineer")?)
                .or(has_scope("control:reconcile")?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/capabilities"),
            super::point::execution_rule()?
                .or(super::action::execution_rule()?)
                .or(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?)
                .or(has_scope("control:read")?)
                .or(has_scope("control:engineer")?)
                .or(has_scope("control:reconcile")?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/operations/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_scope("control:read")?)
                .or(has_resource_operation(EntityType::Point, Operation::Write)?)
                .or(has_scope("point:write")?)
                .or(has_resource_operation(
                    EntityType::Action,
                    Operation::DoAction,
                )?)
                .or(has_scope("action:write")?),
        )
        .await?;
    checker
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/operations/{{id}}/reconcile"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("control:reconcile")?),
        )
        .await?;
    for (method, path) in [
        (Method::POST, "/authorities"),
        (Method::GET, "/authorities/{id}"),
        (Method::POST, "/authorities/{id}/verify"),
        (Method::POST, "/authorities/{id}/invalidate"),
        (Method::GET, "/routes/{device_id}"),
        (Method::PUT, "/routes/{device_id}"),
        (Method::POST, "/routes/{device_id}/verify"),
    ] {
        checker
            .register(
                method,
                format!("{prefix}{ROUTER_PREFIX}{path}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("control:engineer")?),
            )
            .await?;
    }
    Ok(())
}

/// Build authority from authenticated claims, never from client-supplied principal fields.
pub(super) fn caller(
    context: RequestContext,
    scope: &str,
    key: String,
    timeout_ms: Option<u64>,
    expected_revision: Option<String>,
    expected_target: ng_gateway_models::domain::control_request::ControlTargetExpectation,
) -> WebResult<ControlCaller> {
    let received_at = context.received_at;
    let user = context.principal.ok_or(WebError::Unauthorized)?;
    Ok(ControlCaller {
        principal: format!("user:{}", user.user_id),
        user: Some(user),
        scope: scope.into(),
        idempotency_key: key,
        timeout_ms,
        expected_configuration_revision: expected_revision
            .as_deref()
            .map(|value| positive_decimal(value, "Revision"))
            .transpose()?,
        received_at,
        expected_target,
    })
}

fn positive_decimal(value: &str, field: &str) -> WebResult<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0 && *number <= i64::MAX as u64 && number.to_string() == value)
        .ok_or_else(|| {
            WebError::BadRequest(format!(
                "{field} must be a canonical positive decimal string"
            ))
        })
}

/// Read the complete retained details before the original visibility/cancel checks.
async fn details(
    path: ValidatedPath<Uuid>,
    request: HttpRequest,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<ControlOperationDetails>>> {
    let input = path.into_inner();
    let principal = match ControlReadPrincipal::try_from(&request) {
        Ok(value) => value,
        Err(error) => return input.map(|_| Err(error)),
    };
    let context = input.context();
    state
        .gateway
        .control_operation(input)
        .await
        .then(|result| async move {
            let receiving = context.storage_credit();
            let mut details = result.map_err(WebError::from)?.ok_or_else(|| {
                receiving
                    .format(format_args!("Control operation"))
                    .map(WebError::NotFound)
                    .unwrap_or(WebError::TooManyRequests)
            })?;
            let owner = principal.owner(receiving)?;
            if details.operation.principal != owner.as_str()
                && !principal
                    .may_read_all(state.gateway.authentication().as_ref(), receiving)
                    .await?
            {
                return Err(receiving
                    .format(format_args!("Control operation"))
                    .map(WebError::NotFound)
                    .unwrap_or(WebError::TooManyRequests));
            }
            details.can_cancel = details.can_cancel
                && details.operation.principal == owner.as_str()
                && principal
                    .may_write_point(state.gateway.authentication().as_ref(), receiving)
                    .await?;
            Ok(WebResponse::ok(details))
        })
        .await
}

/// Accepted intent never promises an Operate rollback or a remote Cancel confirmation.
async fn cancel(
    path: web::Path<Uuid>,
    context: RequestContext,
    body: RequestJson<CancelControlRequest>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<CustomizeResponder<WebResponse<ControlOperation>>>> {
    let input = body.into_inner();
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .cancel_control_operation(path.into_inner(), input, principal)
        .await
        .map(|result| {
            result
                .map(|operation| {
                    WebResponse::ok(operation)
                        .customize()
                        .with_status(StatusCode::ACCEPTED)
                        .insert_header((header::CACHE_CONTROL, "no-store"))
                })
                .map_err(WebError::from)
        })
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum OperationAudience {
    Mine,
    All,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OperationListQuery {
    audience: Option<OperationAudience>,
    unresolved_only: Option<bool>,
    state: Option<ControlOperationState>,
    channel_id: Option<i32>,
    device_id: Option<i32>,
    authority_id: Option<PhysicalAuthorityId>,
    from: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    before_sequence: Option<String>,
    limit: Option<u32>,
}

/// Native query extraction has no new semantic validation: the original bounds
/// remain inside the handler, before authentication and cursor conversion.
impl Validate for OperationListQuery {
    fn validate(&self) -> Result<(), ValidationErrors> {
        Ok(())
    }
}

impl Parameters for OperationListQuery {
    fn text_peak(query_len: usize) -> io::Result<usize> {
        query::bound::control_operation_text_peak(query_len)
    }

    fn retained_bytes(&self) -> io::Result<usize> {
        Ok(self.before_sequence.as_ref().map_or(0, String::capacity))
    }
}

impl OperationListQuery {
    /// Interpret the original canonical decimal cursor without a temporary String.
    fn cursor(&self, receiving: &DataLease) -> WebResult<Option<i64>> {
        self.before_sequence
            .as_deref()
            .map(|value| {
                let parsed = value.parse::<u64>().ok().filter(|number| {
                    *number > 0
                        && *number <= i64::MAX as u64
                        && value.as_bytes().first().is_some_and(|first| *first != b'0')
                        && value.bytes().all(|byte| byte.is_ascii_digit())
                });
                parsed.map(|number| number as i64).ok_or_else(|| {
                    receiving
                        .format(format_args!(
                            "Cursor sequence must be a canonical positive decimal string"
                        ))
                        .map(WebError::BadRequest)
                        .unwrap_or(WebError::TooManyRequests)
                })
            })
            .transpose()
    }
}

/// Control reads need only verified scalar identity, never another copy of JWT claims.
#[derive(Clone, Copy)]
struct ControlReadPrincipal {
    user_id: i32,
    credential_generation: i64,
}

impl TryFrom<&HttpRequest> for ControlReadPrincipal {
    type Error = WebError;

    fn try_from(request: &HttpRequest) -> WebResult<Self> {
        let extensions = request.extensions();
        let principal = extensions
            .get::<AuthenticatedPrincipal>()
            .ok_or(WebError::Unauthorized)?;
        Ok(Self {
            user_id: principal.user_id,
            credential_generation: principal.credential_generation,
        })
    }
}

impl ControlReadPrincipal {
    /// Preserve the original authenticated user filter with admitted exact text backing.
    fn owner(self, receiving: &DataLease) -> WebResult<BackingOwner<String, ByteLease>> {
        receiving
            .budget()
            .format(format_args!("user:{}", self.user_id))
            .map_err(|_| WebError::TooManyRequests)
    }

    /// Evaluate the same two authority calls and short-circuit order as the original
    /// AnyRole.or(Scope) rule, without cloning claims or building a dynamic rule graph.
    async fn may_read_all(
        self,
        authority: &dyn AuthenticationAuthority,
        receiving: &DataLease,
    ) -> WebResult<bool> {
        // Temporary permission backing retires after the awaited authority calls;
        // only a returned diagnostic is merged into the final response receipt.
        let working = DataLease::from(ByteLease::new(receiving.budget().clone()));
        working
            .grow(size_of::<String>())
            .map_err(|_| WebError::TooManyRequests)?;
        let mut roles = Vec::new();
        roles
            .try_reserve_exact(1)
            .map_err(|_| WebError::TooManyRequests)?;
        if roles.capacity() != 1 {
            return Err(WebError::TooManyRequests);
        }
        roles.push(
            working
                .format(format_args!("{SYSTEM_ADMIN_ROLE_CODE}"))
                .map_err(|_| WebError::TooManyRequests)?,
        );
        let role = Permission::AnyRole(roles);
        let native_error = |_| {
            receiving
                .format(format_args!("{}", RBACError::Primitive))
                .map(WebError::InternalError)
                .unwrap_or(WebError::TooManyRequests)
        };
        if authority
            .authorize(self.user_id, self.credential_generation, &role)
            .await
            .map_err(native_error)?
            .allowed
        {
            return Ok(true);
        }
        let scope = Permission::Scope(
            working
                .format(format_args!("control:read"))
                .map_err(|_| WebError::TooManyRequests)?,
        );
        authority
            .authorize(self.user_id, self.credential_generation, &scope)
            .await
            .map(|decision| decision.allowed)
            .map_err(native_error)
    }

    /// Preserve point.execution_rule's three separate policy observations and OR order.
    async fn may_write_point(
        self,
        authority: &dyn AuthenticationAuthority,
        receiving: &DataLease,
    ) -> WebResult<bool> {
        let working = DataLease::from(ByteLease::new(receiving.budget().clone()));
        working
            .grow(size_of::<String>())
            .map_err(|_| WebError::TooManyRequests)?;
        let mut roles = Vec::new();
        roles
            .try_reserve_exact(1)
            .map_err(|_| WebError::TooManyRequests)?;
        if roles.capacity() != 1 {
            return Err(WebError::TooManyRequests);
        }
        roles.push(
            working
                .format(format_args!("{SYSTEM_ADMIN_ROLE_CODE}"))
                .map_err(|_| WebError::TooManyRequests)?,
        );
        let role = Permission::AnyRole(roles);
        let native_error = |_| {
            receiving
                .format(format_args!("{}", RBACError::Primitive))
                .map(WebError::InternalError)
                .unwrap_or(WebError::TooManyRequests)
        };
        if authority
            .authorize(self.user_id, self.credential_generation, &role)
            .await
            .map_err(native_error)?
            .allowed
        {
            return Ok(true);
        }
        let resource = Permission::Resource {
            resource: working
                .format(format_args!("{}", EntityType::Point))
                .map_err(|_| WebError::TooManyRequests)?,
            operation: working
                .format(format_args!("{}", Operation::Write))
                .map_err(|_| WebError::TooManyRequests)?,
        };
        if authority
            .authorize(self.user_id, self.credential_generation, &resource)
            .await
            .map_err(native_error)?
            .allowed
        {
            return Ok(true);
        }
        let scope = Permission::Scope(
            working
                .format(format_args!("point:write"))
                .map_err(|_| WebError::TooManyRequests)?,
        );
        authority
            .authorize(self.user_id, self.credential_generation, &scope)
            .await
            .map(|decision| decision.allowed)
            .map_err(native_error)
    }
}

/// Receive query, selected audit rows, diagnostics and final output in one arrival domain.
async fn list_operations(
    query: ValidatedQuery<OperationListQuery>,
    request: HttpRequest,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<ControlOperationPage>>> {
    let input = query.into_inner();
    let context = input.context();
    input
        .then(|query| async move {
            let receiving = context.storage_credit();
            let limit = query.limit.unwrap_or(25);
            if !(1..=100).contains(&limit)
                || query.unresolved_only.unwrap_or(false) && query.state.is_some()
                || query.channel_id.is_some_and(|id| id <= 0)
                || query.device_id.is_some_and(|id| id <= 0)
                || query
                    .from
                    .zip(query.until)
                    .is_some_and(|(from, until)| from >= until)
            {
                return Err(receiving
                    .format(format_args!("Invalid control operation search bounds"))
                    .map(WebError::BadRequest)
                    .unwrap_or(WebError::TooManyRequests));
            }
            // The extensions borrow ends before authorization can await. Only these
            // two Copy identifiers cross that boundary; the original claims stay put.
            let principal = ControlReadPrincipal::try_from(&request)?;
            let owner = match query.audience.unwrap_or(OperationAudience::Mine) {
                OperationAudience::Mine => Some(principal.owner(receiving)?),
                OperationAudience::All => {
                    if !principal
                        .may_read_all(state.gateway.authentication().as_ref(), receiving)
                        .await?
                    {
                        return Err(receiving
                            .format(format_args!(
                                "Cross-operator control discovery requires control:read"
                            ))
                            .map(WebError::Forbidden)
                            .unwrap_or(WebError::TooManyRequests));
                    }
                    None
                }
            };
            let before = query.cursor(receiving)?;
            ControlOperationRepository::list(
                &get_db_connection().await?,
                ControlOperationSearch {
                    principal: owner.as_ref().map(|value| value.as_str()),
                    unresolved_only: query.unresolved_only.unwrap_or(false),
                    state: query.state,
                    channel_id: query.channel_id,
                    device_id: query.device_id,
                    authority_id: query.authority_id,
                    from: query.from,
                    until: query.until,
                    before,
                    limit,
                },
                receiving,
            )
            .await
            .map(WebResponse::ok)
            .map_err(|error| WebError::from(error.into_received_error(receiving)))
        })
        .await
}

async fn reconcile(
    path: web::Path<Uuid>,
    body: RequestJson<ReconcileControlRequest>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<ControlOperation>>> {
    let input = body.into_inner();
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .reconcile_control(path.into_inner(), input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn create_authority(
    body: RequestJson<CreateControlAuthority>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<ControlAuthority>>> {
    let input = body.into_inner();
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .create_control_authority(input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn authority(
    path: ValidatedPath<PhysicalAuthorityId>,
) -> RequestInput<WebResult<WebResponse<ControlAuthority>>> {
    let input = path.into_inner();
    let context = input.context();
    input
        .then(|id| async move {
            // Preserve the original connection error's direct WebError classification.
            let database = get_db_connection().await?;
            let authority =
                ControlAuthorityRepository::read_authority(&database, id, context.storage_credit())
                    .await
                    .map_err(|error| error.into_received_error(context.storage_credit()))?
                    .ok_or_else(|| {
                        context
                            .storage_credit()
                            .format(format_args!("Physical authority"))
                            .map(WebError::NotFound)
                            .unwrap_or(WebError::TooManyRequests)
                    })?;
            let authority = authority
                .transfer(context.storage_credit())
                .map_err(|_| WebError::TooManyRequests)?;
            Ok(WebResponse::ok(authority))
        })
        .await
}

async fn verify_authority(
    path: web::Path<PhysicalAuthorityId>,
    body: RequestJson<VerifyControlAuthority>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<ControlAuthority>>> {
    let input = body.into_inner();
    if let Err(error) = positive_decimal(&input.expected_revision, "Revision") {
        return input.map(|_| Err(error));
    }
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .verify_control_authority(path.into_inner(), input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn invalidate_authority(
    path: web::Path<PhysicalAuthorityId>,
    body: RequestJson<VerifyControlAuthority>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<ControlAuthority>>> {
    let input = body.into_inner();
    if let Err(error) = positive_decimal(&input.expected_revision, "Revision") {
        return input.map(|_| Err(error));
    }
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .invalidate_control_authority(path.into_inner(), input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn route(
    path: ValidatedPath<i32>,
) -> RequestInput<WebResult<WebResponse<Option<ControlRouteBinding>>>> {
    let input = path.into_inner();
    let context = input.context();
    input
        .then(|device_id| async move {
            let database = get_db_connection().await?;
            let binding = ControlAuthorityRepository::read_route(
                &database,
                device_id,
                context.storage_credit(),
            )
            .await
            .map_err(|error| error.into_received_error(context.storage_credit()))?;
            let binding = binding
                .map(|binding| binding.transfer(context.storage_credit()))
                .transpose()
                .map_err(|_| WebError::TooManyRequests)?;
            Ok(WebResponse::ok(binding))
        })
        .await
}

async fn propose_route(
    path: web::Path<i32>,
    body: RequestJson<ProposeControlRoute>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<ControlRouteBinding>>> {
    let input = body.into_inner();
    if let Err(error) = input
        .expected_revision
        .as_deref()
        .map(|value| positive_decimal(value, "Revision"))
        .transpose()
    {
        return input.map(|_| Err(error));
    }
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .propose_control_route(path.into_inner(), input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn verify_route(
    path: web::Path<i32>,
    body: RequestJson<VerifyControlAuthority>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<ControlRouteBinding>>> {
    let input = body.into_inner();
    if let Err(error) = positive_decimal(&input.expected_revision, "Revision") {
        return input.map(|_| Err(error));
    }
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .verify_control_route(path.into_inner(), input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn capabilities(
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<ControlCapabilities>> {
    let context = ng_gateway_models::rbac::AuthorizationContext {
        principal: Arc::new(context.principal.ok_or(WebError::Unauthorized)?),
        authority: state.gateway.authentication(),
    };
    let evaluate = |rule: Result<Box<dyn PermRule>, RBACError>| {
        let context = context.clone();
        async move {
            rule.map_err(|error| WebError::InternalError(error.to_string()))?
                .check("GET", "/control/capabilities", context)
                .await
                .map_err(|error| WebError::InternalError(error.to_string()))
        }
    };
    Ok(WebResponse::ok(ControlCapabilities {
        can_write_point: evaluate(super::point::execution_rule()).await?,
        can_execute_action: evaluate(super::action::execution_rule()).await?,
        can_read_all: evaluate(
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])
                .and_then(|rule| Ok(rule.or(has_scope("control:read")?))),
        )
        .await?,
        can_reconcile: evaluate(
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])
                .and_then(|rule| Ok(rule.or(has_scope("control:reconcile")?))),
        )
        .await?,
        can_engineer: evaluate(
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])
                .and_then(|rule| Ok(rule.or(has_scope("control:engineer")?))),
        )
        .await?,
    }))
}

/// Preserve the query-free status read while retaining its original arrival receipt.
async fn status(
    arrival: RequestArrival,
    state: web::Data<Arc<AppState>>,
) -> WebResult<RequestInput<WebResult<WebResponse<ControlServiceStatus>>>> {
    let input = arrival.fixed(())?;
    Ok(state
        .gateway
        .control_status(input)
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from)))
}

/// Preserve the server principal/key lookup without adding the details visibility gate.
async fn find_by_key(
    query: ValidatedQuery<ControlIdentityQuery>,
    request: HttpRequest,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<Option<ControlOperationDetails>>>> {
    let input = query.into_inner();
    let principal = match ControlReadPrincipal::try_from(&request) {
        Ok(value) => value,
        Err(error) => return input.map(|_| Err(error)),
    };
    let owner = match principal.owner(input.storage_credit()).and_then(|owner| {
        owner
            .transfer(input.storage_credit())
            .map_err(|_| WebError::TooManyRequests)
    }) {
        Ok(value) => value,
        Err(error) => return input.map(|_| Err(error)),
    };
    state
        .gateway
        .find_control_operation(input.map(|query| (owner, query.idempotency_key)))
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

#[cfg(test)]
mod ingress_time_tests {
    use super::*;
    use ng_gateway_models::{authentication::AuthenticatedPrincipal, domain::auth::Claims};
    use std::time::{Duration, Instant};

    #[test]
    fn control_caller_keeps_original_time_after_body_and_authentication(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let received_at = Instant::now() - Duration::from_secs(2);
        let context = RequestContext {
            received_at,
            principal: Some(AuthenticatedPrincipal {
                user_id: 7,
                credential_generation: 3,
                bootstrap_required: false,
                claims: Claims {
                    jti: "test-intent".into(),
                    sub: "test-user".into(),
                    iss: "test".into(),
                    aud: None,
                    exp: 100,
                    nbf: 0,
                    iat: 0,
                    user_id: "7".into(),
                    username: "test-user".into(),
                    access_token_expire: 100,
                },
            }),
        };
        let caller = caller(
            context,
            "control",
            "test-key".into(),
            Some(1000),
            None,
            ng_gateway_models::domain::control_request::ControlTargetExpectation {
                channel_id: None,
                device_id: None,
            },
        )?;
        assert_eq!(caller.received_at, received_at);
        assert!(caller.received_at.elapsed() > Duration::from_millis(1000));
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/control/list.rs"]
mod list_tests;

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/control/status.rs"]
mod status_tests;

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/control/read.rs"]
mod read_tests;

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/control/authority_route.rs"]
mod authority_route_tests;

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/control/submit_response.rs"]
mod submit_response_tests;
