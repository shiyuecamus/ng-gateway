//! Authenticated operation evidence and explicit physical-authority engineering.

use web::{Data, Path, ServiceConfig};
pub(super) mod projection;

use self::projection::{ControlDetailsResponse, ControlOperationResponse};
use super::page_projection;
use crate::{
    api::boot::{action, point},
    extractors::{
        query::{bound, Parameters},
        ValidatedPath, ValidatedQuery,
    },
    history_cursor::CursorAuthority,
    ingress::{ApiJsonLimits, RequestArrival, RequestJson},
    middleware::RequestContext,
    rbac::{has_any_role, has_scope},
    response::{error::WebError, handler, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{
    http::{header, Method, StatusCode},
    web, CustomizeResponder, HttpMessage, HttpRequest, Responder,
};
use ng_gateway_contracts::management::{
    control::{
        ControlByKeyRequest, ControlCancelRequest, ControlDetailRequest, ControlKind,
        ControlReconcileRequest, SubmitControl,
    },
    control_history::{
        ControlHistoryPageRequest, ControlHistoryPageView, ControlHistoryRecord, HistoryAudience,
    },
};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, Permission},
    domain::{
        control::{ControlAuthority, ControlOperation, ControlRouteBinding},
        control_request::{
            CancelControlRequest, ControlCaller, ControlCapabilities, ControlRequest,
            ControlServiceStatus, ControlTargetExpectation, ControlValue, CreateControlAuthority,
            ProposeControlRoute, ReconcileControlRequest, VerifyControlAuthority,
        },
    },
    enums::common::{EntityType, Operation},
    error::{rbac::RBACError, storage::StorageError, NGError, NGResult},
    ports::control_history::{ControlHistoryRow, ControlOperationSearch},
    rbac::{AuthorizationContext, PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_models::{
    control::binding::PhysicalAuthorityId,
    identity::{BusinessKey, OperationId},
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::BackingOwner,
};
use std::{io::Result as StdResult, mem::size_of, sync::Arc};
use uuid::Uuid;

pub(super) const ROUTER_PREFIX: &str = "/control";

/// Receive the governed submission without detaching native diagnostics from their input.
pub(super) fn submit_response(
    input: RequestInput<NGResult<ControlOperation>>,
) -> RequestInput<WebResult<WebResponse<ControlOperationResponse>>> {
    let context = input.context();
    input.map(|result| {
        result
            .map(|operation| WebResponse::ok(ControlOperationResponse(operation)))
            .map_err(|error| match error {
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

pub(crate) fn configure_routes(cfg: &mut ServiceConfig, limits: ApiJsonLimits) {
    cfg.app_data(limits.control)
        .route("/capabilities", web::get().to(capabilities))
        .route(
            "/operations",
            web::post().to(handler::RetainedHandler(submit)),
        )
        .route("/status", web::get().to(handler::RetainedHandler(status)))
        .route(
            "/operations",
            web::get().to(handler::RetainedHandler(list_operations)),
        )
        .route(
            "/operations/by-key",
            web::get().to(handler::RetainedHandler(find_by_key)),
        )
        .route(
            "/operations/{id}",
            web::get().to(handler::RetainedHandler(details)),
        )
        .route(
            "/operations/{id}/cancel",
            web::post().to(handler::RetainedHandler(cancel)),
        )
        .route(
            "/operations/{id}/reconcile",
            web::post().to(handler::RetainedHandler(reconcile)),
        )
        .route(
            "/authorities",
            web::post().to(handler::RetainedHandler(create_authority)),
        )
        .route(
            "/authorities/{id}",
            web::get().to(handler::RetainedHandler(authority)),
        )
        .route(
            "/authorities/{id}/verify",
            web::post().to(handler::RetainedHandler(verify_authority)),
        )
        .route(
            "/authorities/{id}/invalidate",
            web::post().to(handler::RetainedHandler(invalidate_authority)),
        )
        .route(
            "/routes/{device_id}",
            web::get().to(handler::RetainedHandler(route)),
        )
        .route(
            "/routes/{device_id}",
            web::put().to(handler::RetainedHandler(propose_route)),
        )
        .route(
            "/routes/{device_id}/verify",
            web::post().to(handler::RetainedHandler(verify_route)),
        );
}

pub(crate) async fn init_rbac_rules(
    prefix: &str,
    checker: &dyn PermChecker,
) -> WebResult<(), RBACError> {
    checker
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/operations"),
            point::execution_rule()?.or(action::execution_rule()?),
        )
        .await?;
    checker
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/operations/{{id}}/cancel"),
            point::execution_rule()?,
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/operations"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_scope("control:read")?)
                .or(point::execution_rule()?)
                .or(action::execution_rule()?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/operations/by-key"),
            point::execution_rule()?
                .or(action::execution_rule()?)
                .or(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?)
                .or(has_scope("control:read")?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/status"),
            point::execution_rule()?
                .or(action::execution_rule()?)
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
            point::execution_rule()?
                .or(action::execution_rule()?)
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
                .or(point::execution_rule()?)
                .or(action::execution_rule()?),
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

/// Verify the exact kind before even looking up an old idempotency key. The core
/// repeats the actual kind-specific authority check before durable registration.
async fn submit(
    body: RequestJson<SubmitControl>,
    state: Data<ManagementServices>,
    context: RequestContext,
) -> RequestInput<WebResult<WebResponse<ControlOperationResponse>>> {
    let input = body.into_inner();
    let permission = async {
        let rule = match input.operation {
            ControlKind::PointWrite => point::execution_rule(),
            ControlKind::Action => action::execution_rule(),
        }?;
        let principal = context.principal.clone().ok_or(WebError::Unauthorized)?;
        if !rule
            .check(
                "POST",
                "/control/operations",
                AuthorizationContext {
                    principal: Arc::new(principal),
                    authority: Arc::clone(&state.authentication),
                },
            )
            .await?
        {
            return Err(WebError::Forbidden(
                "this operation is not authorized".into(),
            ));
        }
        Ok(())
    }
    .await;
    if let Err(error) = permission {
        return input.map(|_| Err(error));
    }
    let retained = input.storage_credit().clone();
    let command = input.map(|payload| {
        let invalid_id =
            |_| WebError::BadRequest("a positive target, device and channel are required".into());
        let caller = caller(
            context,
            "control",
            admit_key(&payload.idempotency_key, &retained)?,
            payload.timeout_ms.map(u64::from),
            Some(payload.expected_configuration_revision),
            ControlTargetExpectation {
                channel_id: Some(payload.expected_channel_id.try_into().map_err(invalid_id)?),
                device_id: Some(payload.expected_device_id.try_into().map_err(invalid_id)?),
            },
        )?;
        let request = match payload.operation {
            ControlKind::PointWrite => ControlRequest::PointWrite {
                point_id: payload.target_id.try_into().map_err(invalid_id)?,
                value: ControlValue::Json(payload.input),
            },
            ControlKind::Action => ControlRequest::Action {
                action_id: payload.target_id.try_into().map_err(invalid_id)?,
                params: payload.input,
            },
        };
        Ok::<_, WebError>((request, caller))
    });
    match command.transpose() {
        Ok(input) => submit_response(state.control_operations.submit_control(input).await),
        Err(error) => error.map(Err),
    }
}

/// The decoded request string stays live while the shared business key is allocated.
fn admit_key(text: &str, retained: &DataLease) -> WebResult<BusinessKey> {
    let bytes = BusinessKey::required_backing(text)
        .map_err(|_| WebError::BadRequest("invalid control business key".into()))?;
    retained
        .grow(bytes)
        .map_err(|_| WebError::TooManyRequests)?;
    text.parse()
        .map_err(|_| WebError::BadRequest("invalid control business key".into()))
}

/// Build authority from authenticated claims, never from client-supplied principal fields.
fn caller(
    context: RequestContext,
    scope: &str,
    key: BusinessKey,
    timeout_ms: Option<u64>,
    expected_revision: Option<String>,
    expected_target: ControlTargetExpectation,
) -> WebResult<ControlCaller> {
    let received_at = context.received_at;
    let user = context.principal.ok_or(WebError::Unauthorized)?;
    Ok(ControlCaller {
        broker: None,
        principal: format!("user:{}", user.user_id),
        user: Some(user),
        scope: scope.into(),
        idempotency_key: key,
        timeout_ms,
        expected_configuration_revision: expected_revision
            .as_deref()
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| WebError::BadRequest("invalid configuration revision".into()))
            })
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
    path: ValidatedPath<ControlDetailRequest>,
    request: HttpRequest,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<ControlDetailsResponse>>> {
    let input = path.into_inner().map(|ControlDetailRequest(id)| id);
    let principal = match ControlReadPrincipal::try_from(&request) {
        Ok(value) => value,
        Err(error) => return input.map(|_| Err(error)),
    };
    let context = input.context();
    state
        .control_operations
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
                && principal
                    .read_all_policy_revision(state.authentication.as_ref(), receiving)
                    .await?
                    .is_none()
            {
                return Err(receiving
                    .format(format_args!("Control operation"))
                    .map(WebError::NotFound)
                    .unwrap_or(WebError::TooManyRequests));
            }
            details.can_cancel = details.can_cancel
                && details.operation.principal == owner.as_str()
                && principal
                    .may_write_point(state.authentication.as_ref(), receiving)
                    .await?;
            Ok(WebResponse::ok(ControlDetailsResponse(details)))
        })
        .await
}

/// Accepted intent never promises an Operate rollback or a remote Cancel confirmation.
async fn cancel(
    path: Path<OperationId>,
    context: RequestContext,
    body: RequestJson<ControlCancelRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<CustomizeResponder<WebResponse<ControlOperationResponse>>>> {
    let input = body.into_inner();
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    let retained = input.storage_credit().clone();
    let input = match input
        .map(|body| {
            Ok::<_, WebError>(CancelControlRequest {
                idempotency_key: admit_key(&body.idempotency_key, &retained)?,
                expected_fingerprint: body.expected_fingerprint,
                reason: body.reason,
            })
        })
        .transpose()
    {
        Ok(input) => input,
        Err(error) => return error.map(Err),
    };
    state
        .control_operations
        .cancel_control_operation(path.into_inner(), input, principal)
        .await
        .map(|result| {
            result
                .map(|operation| {
                    WebResponse::ok(ControlOperationResponse(operation))
                        .customize()
                        .with_status(StatusCode::ACCEPTED)
                        .insert_header((header::CACHE_CONTROL, "no-store"))
                })
                .map_err(WebError::from)
        })
}

impl Parameters for ControlHistoryPageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::control_operation_text_peak(query_len)
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        Ok(self.cursor.as_ref().map_or(0, String::capacity))
    }
}

/// Control reads need only verified scalar identity, never another copy of JWT claims.
#[derive(Clone, Copy)]
struct ControlReadPrincipal {
    user_id: i32,
    credential_generation: i64,
}

impl From<&AuthenticatedPrincipal> for ControlReadPrincipal {
    fn from(principal: &AuthenticatedPrincipal) -> Self {
        Self {
            user_id: principal.user_id,
            credential_generation: principal.credential_generation,
        }
    }
}

impl TryFrom<&HttpRequest> for ControlReadPrincipal {
    type Error = WebError;

    fn try_from(request: &HttpRequest) -> WebResult<Self> {
        let extensions = request.extensions();
        extensions
            .get::<AuthenticatedPrincipal>()
            .map(Self::from)
            .ok_or(WebError::Unauthorized)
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

    /// Return the successful policy observation in the original role-then-scope order.
    async fn read_all_policy_revision(
        self,
        authority: &dyn AuthenticationAuthority,
        receiving: &DataLease,
    ) -> WebResult<Option<i64>> {
        // Temporary permission backing retires after the awaited authority calls.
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
        let decision = authority
            .authorize(self.user_id, self.credential_generation, &role)
            .await
            .map_err(WebError::from)?;
        if decision.allowed {
            return Ok(Some(decision.policy_revision));
        }
        let scope = Permission::Scope(
            working
                .format(format_args!("control:read"))
                .map_err(|_| WebError::TooManyRequests)?,
        );
        authority
            .authorize(self.user_id, self.credential_generation, &scope)
            .await
            .map(|decision| decision.allowed.then_some(decision.policy_revision))
            .map_err(WebError::from)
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
        if authority
            .authorize(self.user_id, self.credential_generation, &role)
            .await
            .map_err(WebError::from)?
            .allowed
        {
            return Ok(true);
        }
        let resource = Permission::Resource {
            resource: working
                .format(format_args!("{}", EntityType::Point))
                .map_err(|_| WebError::TooManyRequests)?,
            operation: working
                .format(format_args!("{}", Operation::WritePoint))
                .map_err(|_| WebError::TooManyRequests)?,
        };
        if authority
            .authorize(self.user_id, self.credential_generation, &resource)
            .await
            .map_err(WebError::from)?
            .allowed
        {
            return Ok(true);
        }
        let scope = Permission::Scope(
            working
                .format(format_args!("point:execute"))
                .map_err(|_| WebError::TooManyRequests)?,
        );
        authority
            .authorize(self.user_id, self.credential_generation, &scope)
            .await
            .map(|decision| decision.allowed)
            .map_err(WebError::from)
    }
}

/// Receive query, selected audit rows, diagnostics and final output in one arrival domain.
async fn list_operations(
    query: ValidatedQuery<ControlHistoryPageRequest>,
    request: HttpRequest,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<ControlHistoryPageView>>> {
    let input = query.into_inner();
    let context = input.context();
    input
        .then(|query| async move {
            let retention = context.into_parts().retention;
            let receiving = retention.storage_credit();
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
            // Bound the continuation to verified scalar identity and the current policy decision.
            let (principal, session_id) = {
                let extensions = request.extensions();
                let authenticated = extensions
                    .get::<AuthenticatedPrincipal>()
                    .ok_or(WebError::Unauthorized)?;
                (
                    ControlReadPrincipal::from(authenticated),
                    Uuid::parse_str(&authenticated.claims.jti)
                        .map_err(|_| WebError::Unauthorized)?,
                )
            };
            let (owner, policy_revision) = match query.audience.unwrap_or_default() {
                HistoryAudience::Mine => (Some(principal.owner(receiving)?), None),
                HistoryAudience::All => {
                    let revision = principal
                        .read_all_policy_revision(state.authentication.as_ref(), receiving)
                        .await?
                        .ok_or_else(|| {
                            receiving
                                .format(format_args!(
                                    "Cross-operator control discovery requires control:read"
                                ))
                                .map(WebError::Forbidden)
                                .unwrap_or(WebError::TooManyRequests)
                        })?;
                    (None, Some(revision))
                }
            };
            let authority = CursorAuthority {
                user_id: principal.user_id,
                credential_generation: principal.credential_generation,
                session_id,
                read_all_policy_revision: policy_revision,
            };
            let mut search = ControlOperationSearch {
                principal: owner.as_ref().map(|value| value.as_str()),
                unresolved_only: query.unresolved_only.unwrap_or(false),
                state: query.state,
                channel_id: query.channel_id,
                device_id: query.device_id,
                authority_id: query.authority_id,
                from: query.from,
                until: query.until,
                continuation: None,
                limit,
            };
            if let Some(token) = query.cursor.as_deref() {
                search.continuation = Some(
                    state
                        .history_cursor
                        .open(token, authority, &search)
                        .ok_or_else(|| {
                            receiving
                                .format(format_args!("Invalid control history cursor"))
                                .map(WebError::BadRequest)
                                .unwrap_or(WebError::TooManyRequests)
                        })?,
                );
            }
            if !state.readiness.is_ready() {
                return Err(StorageError::StorageUnavailable.into());
            }
            let selected = state.control_history.list(search, &retention).await?;
            let next_cursor = selected
                .continuation
                .map(|position| {
                    state
                        .history_cursor
                        .seal(position, authority, &search, receiving)
                })
                .transpose()?;
            let items = page_projection::rows(selected.items, &retention, history_record)?;
            Ok(WebResponse::ok(ControlHistoryPageView {
                items,
                next_cursor,
            }))
        })
        .await
}

/// Move the retained row into the independent public response root.
fn history_record(row: ControlHistoryRow) -> ControlHistoryRecord {
    ControlHistoryRecord {
        record_sequence: row.record_sequence,
        operation_id: row.operation_id.into(),
        principal: row.principal,
        scope: row.scope,
        channel_id: row.channel_id,
        device_id: row.device_id,
        authority_id: row.authority_id,
        state: row.state,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

async fn reconcile(
    path: Path<OperationId>,
    body: RequestJson<ControlReconcileRequest>,
    context: RequestContext,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<ControlOperationResponse>>> {
    let input = body.into_inner();
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    let input = input.map(|body| ReconcileControlRequest {
        expected_fingerprint: body.expected_fingerprint,
        reason: body.reason,
        evidence: body.evidence,
    });
    state
        .control_operations
        .reconcile_control(path.into_inner(), input, principal)
        .await
        .map(|result| {
            result
                .map(|operation| WebResponse::ok(ControlOperationResponse(operation)))
                .map_err(WebError::from)
        })
}

async fn create_authority(
    body: RequestJson<CreateControlAuthority>,
    context: RequestContext,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<ControlAuthority>>> {
    let input = body.into_inner();
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .control_operations
        .create_control_authority(input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn authority(
    path: ValidatedPath<PhysicalAuthorityId>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<ControlAuthority>>> {
    let input = path.into_inner();
    let retention = input.context().into_parts().retention;
    input
        .then(|id| async move {
            if !state.readiness.is_ready() {
                return Err(StorageError::StorageUnavailable.into());
            }
            let authority = state
                .control_bindings
                .read_authority(id, &retention)
                .await?
                .ok_or_else(|| {
                    retention
                        .storage_credit()
                        .format(format_args!("Physical authority"))
                        .map(WebError::NotFound)
                        .unwrap_or(WebError::TooManyRequests)
                })?;
            Ok(WebResponse::ok(authority))
        })
        .await
}

async fn verify_authority(
    path: Path<PhysicalAuthorityId>,
    body: RequestJson<VerifyControlAuthority>,
    context: RequestContext,
    state: Data<ManagementServices>,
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
        .control_operations
        .verify_control_authority(path.into_inner(), input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn invalidate_authority(
    path: Path<PhysicalAuthorityId>,
    body: RequestJson<VerifyControlAuthority>,
    context: RequestContext,
    state: Data<ManagementServices>,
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
        .control_operations
        .invalidate_control_authority(path.into_inner(), input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn route(
    path: ValidatedPath<i32>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<Option<ControlRouteBinding>>>> {
    let input = path.into_inner();
    let retention = input.context().into_parts().retention;
    input
        .then(|device_id| async move {
            if !state.readiness.is_ready() {
                return Err(StorageError::StorageUnavailable.into());
            }
            let binding = state
                .control_bindings
                .read_route(
                    device_id.try_into().map_err(|_| {
                        WebError::BadRequest("positive route device required".into())
                    })?,
                    &retention,
                )
                .await?;
            Ok(WebResponse::ok(binding))
        })
        .await
}

async fn propose_route(
    path: Path<i32>,
    body: RequestJson<ProposeControlRoute>,
    context: RequestContext,
    state: Data<ManagementServices>,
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
    let Ok(device_id) = path.into_inner().try_into() else {
        return input.map(|_| {
            Err(WebError::BadRequest(
                "positive route device required".into(),
            ))
        });
    };
    state
        .control_operations
        .propose_control_route(device_id, input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn verify_route(
    path: Path<i32>,
    body: RequestJson<VerifyControlAuthority>,
    context: RequestContext,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<ControlRouteBinding>>> {
    let input = body.into_inner();
    if let Err(error) = positive_decimal(&input.expected_revision, "Revision") {
        return input.map(|_| Err(error));
    }
    let principal = match context.principal {
        Some(value) => value,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    let Ok(device_id) = path.into_inner().try_into() else {
        return input.map(|_| {
            Err(WebError::BadRequest(
                "positive route device required".into(),
            ))
        });
    };
    state
        .control_operations
        .verify_control_route(device_id, input, principal)
        .await
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from))
}

async fn capabilities(
    context: RequestContext,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<ControlCapabilities>> {
    let context = AuthorizationContext {
        principal: Arc::new(context.principal.ok_or(WebError::Unauthorized)?),
        authority: Arc::clone(&state.authentication),
    };
    let evaluate = |rule: Result<Box<dyn PermRule>, RBACError>| {
        let context = context.clone();
        async move {
            rule.map_err(WebError::from)?
                .check("GET", "/control/capabilities", context)
                .await
                .map_err(WebError::from)
        }
    };
    Ok(WebResponse::ok(ControlCapabilities {
        can_write_point: evaluate(point::execution_rule()).await?,
        can_execute_action: evaluate(action::execution_rule()).await?,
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
    state: Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<ControlServiceStatus>>>> {
    let input = arrival.fixed(())?;
    Ok(state
        .control_operations
        .control_status(input)
        .map(|result| result.map(WebResponse::ok).map_err(WebError::from)))
}

/// Preserve the server principal/key lookup without adding the details visibility gate.
async fn find_by_key(
    query: ValidatedQuery<ControlByKeyRequest>,
    request: HttpRequest,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<Option<ControlDetailsResponse>>>> {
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
    let key = match admit_key(&input.idempotency_key, input.storage_credit()) {
        Ok(key) => key,
        Err(error) => return input.map(|_| Err(error)),
    };
    state
        .control_operations
        .find_control_operation(input.map(|_| (owner, key)))
        .await
        .map(|result| {
            result
                .map(|details| WebResponse::ok(details.map(ControlDetailsResponse)))
                .map_err(WebError::from)
        })
}

#[cfg(test)]
mod ingress_time_tests {
    use super::*;
    use ng_gateway_domain::{
        authentication::AuthenticatedPrincipal,
        domain::{auth::Claims, control_request::ControlTargetExpectation},
    };
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{
        error::Error as StdError,
        time::{Duration, Instant},
    };

    #[test]
    fn business_keys_require_the_shared_layout_while_the_original_is_retained(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(4096)?;
        let baseline = original.used_bytes();
        let key = "键".repeat(85) + "x";
        let receipt = DataLease::from(original.reserve(key.capacity()).ok_or("input")?);
        let bytes = (2 * size_of::<usize>() + key.len()).next_multiple_of(align_of::<usize>());
        let pressure = original
            .reserve(original.limit() - original.used_bytes() - bytes + 1)
            .ok_or("pressure")?;
        assert!(matches!(
            admit_key(&key, &receipt),
            Err(WebError::TooManyRequests)
        ));
        assert_eq!(receipt.bytes(), key.capacity());
        drop(pressure);
        let shared = admit_key(&key, &receipt)?;
        assert_eq!(shared.as_ref(), key);
        assert_eq!(receipt.bytes(), key.capacity() + bytes);
        let last = shared.clone();
        drop(shared);
        assert!(matches!(
            admit_key(" ", &receipt),
            Err(WebError::BadRequest(_))
        ));
        assert_eq!(receipt.bytes(), key.capacity() + bytes);
        drop((last, key, receipt));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn control_caller_keeps_original_time_after_body_and_authentication(
    ) -> Result<(), Box<dyn StdError>> {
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
            "test-key".parse()?,
            Some(1000),
            None,
            ControlTargetExpectation {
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
#[path = "../../../../tests/unit/api/boot/control/list/mod.rs"]
mod list_tests;

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/control/status.rs"]
mod status_tests;

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/control/read.rs"]
mod read_tests;

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/control/authority_route.rs"]
mod authority_route_tests;

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/control/submit_response.rs"]
mod submit_response_tests;
