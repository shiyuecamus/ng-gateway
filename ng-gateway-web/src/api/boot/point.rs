mod receiver;

use crate::ingress::RequestArrival;
use crate::ingress::{ApiJsonLimits, RequestJson};
use ng_gateway_models::web::input::RequestInput;
use std::sync::Arc;

use crate::extractors::{ValidatedJson, ValidatedPath, ValidatedQuery};
use actix_web::{http::Method, web};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    domain::{
        common::{BatchDeletePayload, ClearByDevicePayload, PageResult, PathId},
        point::{NewPoint, PointInfo, PointPageParams, UpdatePoint, WritePointPayload},
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::point::PointRepository;
use sea_orm::IntoActiveModel;
use tracing::{info, instrument};

use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};

pub(super) const ROUTER_PREFIX: &str = "/point";

/// Configure point routes
///
/// # Description
/// Registers all point management endpoints with the Actix web service
///
/// # Routes
/// - GET `/list`: Retrieve a list of all points
/// - GET `/page`: Retrieve paginated list of points
/// - GET `/detail/{id}`: Retrieve point details by ID
/// - POST `/create`: Create a new point
/// - PUT `/update`: Update point information
/// - DELETE `/delete/{id}`: Delete point
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig, limits: ApiJsonLimits) {
    cfg.route("", web::post().to(create))
        .route("", web::put().to(update))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/batch-delete", web::post().to(batch_delete))
        .route("/clear", web::post().to(clear))
        .service(
            web::resource("/write")
                .app_data(limits.control)
                .route(web::post().to(write)),
        )
        .route("/{id}", web::delete().to(delete));
}

/// Initialize RBAC rules for point module
///
/// # Description
/// Sets up role-based access control rules for the point management endpoints
///
/// # Parameters
/// - `router_prefix`: Base URL prefix for all routes
/// - `perm_checker`: Permission checker instance for registering rules
///
/// # Returns
/// - `WebResult<()>`: Success or error result
#[inline]
#[instrument(name = "init-point-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    let rules = vec![
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/detail/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Point, Operation::Read)?)
                .or(has_scope("point:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/list"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/page"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Point, Operation::Read)?)
                .or(has_scope("point:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Point,
                    Operation::Create,
                )?)
                .or(has_scope("point:create")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Point, Operation::Write)?)
                .or(has_scope("point:write")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Point,
                    Operation::Delete,
                )?)
                .or(has_scope("point:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/batch-delete"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Point,
                    Operation::Delete,
                )?)
                .or(has_scope("point:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/clear"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Point,
                    Operation::Delete,
                )?)
                .or(has_scope("point:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/write"),
            execution_rule()?,
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Point module RBAC rules initialized successfully");
    Ok(())
}

/// Receive the complete point DTO while retaining its original request domain.
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<PointInfo>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match PointRepository::detail(req.id, input.storage_credit()).await {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            return Ok(input.map(|()| Err(WebError::NotFound(EntityType::Point.to_string()))))
        }
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_detail(snapshot, input))
}

/// Retrieve all points
///
/// Endpoint
/// `GET /api/point/list`
///
/// Authorization
/// Requires `system_admin` role
///
/// Returns
/// - The complete list and its original receiving receipt.
async fn list(
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<PointInfo>>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match PointRepository::list(input.storage_credit()).await {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_list(snapshot, input))
}

/// Retrieve paginated list of points
///
/// Endpoint
/// `GET /api/point/page`
///
/// Parameters
/// - Query parameters matching `PointPageParams`
///
/// Authorization
/// Requires either `system_admin` role or point read permission
///
/// Returns
/// - The original page shape and its receiving receipt.
async fn page(
    params: ValidatedQuery<PointPageParams>,
) -> RequestInput<WebResult<WebResponse<PageResult<PointInfo>>>> {
    let input = params.into_inner();
    let receiving = input.context();
    let result = input
        .then(|params| async { PointRepository::page(params, receiving.storage_credit()).await })
        .await;
    match result.transpose() {
        Ok(snapshot) => {
            let parts = snapshot.into_parts();
            receiver::receive_page(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
}

/// Create a new point
///
/// # Endpoint
/// `POST /api/point/create`
///
/// # Authorization
/// Requires `system_admin` role
/// Point create permission on the Point resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When point data is invalid
/// - Internal Server Error (500): When point creation fails
pub async fn create(
    point: ValidatedJson<NewPoint>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = point.into_inner();
    if let Err(error) = state
        .validator
        .validate_input(&input, Operation::Create, |value| {
            Ok(value.into_active_model())
        })
        .await
    {
        return input.map(|_| Err(error));
    }
    let result = {
        let input = match input.singleton().transpose() {
            Ok(input) => input,
            Err(error) => return error.map(|_| Err(WebError::TooManyRequests)),
        };
        state.gateway.create_points(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Update an existing point
///
/// # Endpoint
/// `PUT /api/point/update`
///
/// # Authorization
/// Requires `system_admin` role
/// Point write permission on the Point resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When point data is invalid
/// - Not Found (404): When point is not found
/// - Internal Server Error (500): When point update fails
pub async fn update(
    point: ValidatedJson<UpdatePoint>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = point.into_inner();
    if let Err(error) = state
        .validator
        .validate_input(&input, Operation::Write, |value| {
            Ok(value.into_active_model())
        })
        .await
    {
        return input.map(|_| Err(error));
    }
    let result = {
        let input = match input.singleton().transpose() {
            Ok(input) => input,
            Err(error) => return error.map(|_| Err(WebError::TooManyRequests)),
        };
        state.gateway.update_points(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Delete an existing point
///
/// # Endpoint
/// `DELETE /api/point/delete/{id}`
///
/// # Authorization
/// Requires `system_admin` role
/// Point delete permission on the Point resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Not Found (404): When point is not found
/// - Internal Server Error (500): When point deletion fails
pub async fn delete(
    params: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = match arrival.fixed(params.id)?.singleton().transpose() {
        Ok(input) => input,
        Err(error) => return Ok(error.map(|_| Err(WebError::TooManyRequests))),
    };
    let result = state.gateway.delete_points(input).await;
    Ok(result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    }))
}

/// Batch delete points by IDs
///
/// # Endpoint
/// `POST /api/point/batch-delete`
///
/// # Authorization
/// Requires `system_admin` role or point delete permission
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
pub async fn batch_delete(
    payload: ValidatedJson<BatchDeletePayload>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .gateway
        .delete_points(payload.into_inner().map(|payload| payload.ids))
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Clear all points for a given device
///
/// # Endpoint
/// `POST /api/point/clear`
///
/// # Authorization
/// Requires `system_admin` role or point delete permission
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
pub async fn clear(
    payload: ValidatedJson<ClearByDevicePayload>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = payload.into_inner();
    let ids = match PointRepository::find_ids_by_device_id(input.device_id).await {
        Ok(ids) => ids,
        Err(error) => return input.map(|_| Err(error.into())),
    };
    let ids = match input.derive(|| {
        let mut scope = crate::ingress::decode::Scope::new(input.origin().allocation_budget());
        let copy = crate::ingress::decode::Decode::copy_value(&ids, &mut scope)
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
        Ok((copy, scope.into_credit()))
    }) {
        Ok(ids) => ids,
        Err(_) => return input.map(|_| Err(WebError::TooManyRequests)),
    };
    let result = state.gateway.delete_points(ids).await;
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Register a control request after server-side permission enforcement.
#[instrument(name = "point-write", skip_all)]
pub async fn write(
    body: RequestJson<WritePointPayload>,
    state: web::Data<Arc<AppState>>,
    context: RequestContext,
) -> RequestInput<WebResult<WebResponse<ng_gateway_models::domain::control::ControlOperation>>> {
    let input = body.into_inner().map(|payload| {
        let caller = super::control::caller(
            context,
            "control",
            payload.idempotency_key,
            payload.timeout_ms,
            payload.expected_configuration_revision,
            ng_gateway_models::domain::control_request::ControlTargetExpectation {
                channel_id: payload.expected_channel_id,
                device_id: payload.expected_device_id,
            },
        )?;
        Ok::<_, WebError>((
            ng_gateway_models::domain::control_request::ControlRequest::PointWrite {
                point_id: payload.point_id,
                value: ng_gateway_models::domain::control_request::ControlValue::Json(
                    payload.value,
                ),
            },
            caller,
        ))
    });
    let input = match input.transpose() {
        Ok(value) => value,
        Err(error) => return error.map(Err),
    };
    super::control::submit_response(state.gateway.submit_control(input).await)
}

/// Keep the operator capability and route policy identical.
pub(super) fn execution_rule() -> Result<Box<dyn PermRule>, RBACError> {
    Ok(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
        .or(has_resource_operation(EntityType::Point, Operation::Write)?)
        .or(has_scope("point:write")?))
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/point/point.rs"]
mod receiving_tests;
