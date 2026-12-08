use web::{Data, ServiceConfig};
mod receiver;

use super::{control::projection::ControlOperationResponse, topology};

use crate::{
    api::boot::control,
    extractors::{
        query::{page_sort, page_window},
        ValidatedJson, ValidatedPath, ValidatedQuery,
    },
    ingress::{decode::copy_for_validation, ApiJsonLimits, RequestArrival, RequestJson},
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{error::WebError, handler, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{http::Method, web};
use ng_gateway_contracts::management::{
    point::{
        PointCreateRequest, PointCreateView, PointDetailRequest, PointDetailView, PointListView,
        PointPageRequest, PointPageView, PointUpdateRequest, PointUpdateView,
    },
    topology::{BatchDeleteRequest, ClearByDeviceRequest},
};
use ng_gateway_domain::{
    domain::{
        common::PathId,
        control_request::{ControlRequest, ControlTargetExpectation, ControlValue},
        point::{NewPoint, PointPageQuery, UpdatePoint, WritePointPayload},
    },
    enums::common::{AccessMode, DataPointType, EntityType, Operation},
    error::rbac::RBACError,
    ports::topology::PointRead,
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::admission::DataLease;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/point";

async fn require_unique_key(
    state: &ManagementServices,
    device_id: i32,
    key: &str,
    excluded: Option<i32>,
) -> WebResult<()> {
    if state
        .configuration_conflicts()?
        .point_key_exists(device_id, key, excluded)
        .await?
    {
        return Err(WebError::BadRequest(
            "duplicate entity for device ID and key".into(),
        ));
    }
    Ok(())
}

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
pub(crate) fn configure_routes(cfg: &mut ServiceConfig, limits: ApiJsonLimits) {
    cfg.route("", web::post().to(handler::RetainedHandler(create)))
        .route("", web::put().to(handler::RetainedHandler(update)))
        .route("/list", web::get().to(handler::RetainedHandler(list)))
        .route("/page", web::get().to(handler::RetainedHandler(page)))
        .route(
            "/detail/{id}",
            web::get().to(handler::RetainedHandler(get_by_id)),
        )
        .route(
            "/batch-delete",
            web::post().to(handler::RetainedHandler(batch_delete)),
        )
        .route("/clear", web::post().to(handler::RetainedHandler(clear)))
        .service(
            web::resource("/write")
                .app_data(limits.control)
                .route(web::post().to(handler::RetainedHandler(write))),
        )
        .route("/{id}", web::delete().to(handler::RetainedHandler(delete)));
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
#[instrument(name = "init-point-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
    req: ValidatedPath<PointDetailRequest>,
    arrival: RequestArrival,
    state: Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<PointDetailView>>>> {
    let input = arrival.fixed(())?.map(|()| PointRead::Detail(req.id));
    Ok(state.topology.points(input, receiver::receive_detail).await)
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
    state: Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<PointListView>>>> {
    let input = arrival.fixed(())?.map(|()| PointRead::List);
    Ok(state.topology.points(input, receiver::receive_list).await)
}

/// Retrieve paginated list of points
///
/// Endpoint
/// `GET /api/point/page`
///
/// Parameters
/// Accepts `page`, `page_size`, point filters, `sort_by`, and `sort_order`.
///
/// Authorization
/// Requires either `system_admin` role or point read permission
///
/// Returns
/// A `PointPageView` payload with a lossless decimal total and an admitted receipt.
async fn page(
    params: ValidatedQuery<PointPageRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<PointPageView>>> {
    let parts = params.into_inner().into_parts();
    match page_query(parts.value, parts.retention.storage_credit()) {
        Ok(query) => {
            state
                .topology
                .points(
                    parts.retention.wrap(PointRead::Page(query)),
                    receiver::receive_page,
                )
                .await
        }
        Err(error) => parts.retention.wrap(Err(error)),
    }
}

/// Validate the window and preserve the original repository sort selection.
fn page_query(params: PointPageRequest, receiving: &DataLease) -> WebResult<PointPageQuery> {
    Ok(PointPageQuery {
        window: page_window(params.window(), receiving)?,
        name: params.name,
        key: params.key,
        device_id: params.device_id,
        r#type: params.r#type,
        data_type: params.data_type,
        access_mode: params.access_mode,
        sort: page_sort(params.sort_by, params.sort_order),
    })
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
    point: ValidatedJson<PointCreateRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<PointCreateView>>> {
    let input = point.into_inner();
    let point_type = match DataPointType::try_from(input.r#type) {
        Ok(value) => value,
        Err(error) => return input.map(|_| Err(WebError::BadRequest(error.to_string()))),
    };
    let access_mode = match AccessMode::try_from(input.access_mode) {
        Ok(value) => value,
        Err(error) => return input.map(|_| Err(WebError::BadRequest(error.to_string()))),
    };
    let validation = async {
        let checked = copy_for_validation(&input)?;
        require_unique_key(&state, checked.device_id, &checked.key, None).await
    }
    .await;
    if let Err(error) = validation {
        return input.map(|_| Err(error));
    }
    let result = {
        let command = input.map(|request| NewPoint {
            device_id: request.device_id,
            name: request.name,
            key: request.key,
            r#type: point_type,
            data_type: request.data_type,
            access_mode,
            unit: request.unit,
            min_value: request.min_value,
            max_value: request.max_value,
            transform_data_type: request.transform_data_type,
            transform_scale: request.transform_scale,
            transform_offset: request.transform_offset,
            transform_negate: request.transform_negate,
            driver_config: request.driver_config,
        });
        let input = match command.singleton().transpose() {
            Ok(input) => input,
            Err(error) => return error.map(|_| Err(WebError::TooManyRequests)),
        };
        state.point_commands.create_points(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(PointCreateView(true)))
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
    point: ValidatedJson<PointUpdateRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<PointUpdateView>>> {
    let input = point.into_inner();
    let point_type = match DataPointType::try_from(input.r#type) {
        Ok(value) => value,
        Err(error) => return input.map(|_| Err(WebError::BadRequest(error.to_string()))),
    };
    let access_mode = match AccessMode::try_from(input.access_mode) {
        Ok(value) => value,
        Err(error) => return input.map(|_| Err(WebError::BadRequest(error.to_string()))),
    };
    let validation = async {
        let checked = copy_for_validation(&input)?;
        require_unique_key(&state, checked.device_id, &checked.key, Some(checked.id)).await
    }
    .await;
    if let Err(error) = validation {
        return input.map(|_| Err(error));
    }
    let result = {
        let command = input.map(|request| UpdatePoint {
            id: request.id,
            device_id: request.device_id,
            name: request.name,
            key: request.key,
            r#type: point_type,
            data_type: request.data_type,
            access_mode,
            unit: topology::nullable_update(request.unit),
            min_value: topology::nullable_update(request.min_value),
            max_value: topology::nullable_update(request.max_value),
            transform_data_type: topology::nullable_update(request.transform_data_type),
            transform_scale: topology::nullable_update(request.transform_scale),
            transform_offset: topology::nullable_update(request.transform_offset),
            transform_negate: request.transform_negate,
            driver_config: request.driver_config,
        });
        let input = match command.singleton().transpose() {
            Ok(input) => input,
            Err(error) => return error.map(|_| Err(WebError::TooManyRequests)),
        };
        state.point_commands.update_points(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(PointUpdateView(true)))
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
    state: Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = match arrival.fixed(params.id)?.singleton().transpose() {
        Ok(input) => input,
        Err(error) => return Ok(error.map(|_| Err(WebError::TooManyRequests))),
    };
    let result = state.point_commands.delete_points(input).await;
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
    payload: ValidatedJson<BatchDeleteRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .point_commands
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
    payload: ValidatedJson<ClearByDeviceRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = payload.into_inner();
    let reader = match state.topology.reader() {
        Ok(reader) => reader,
        Err(error) => return input.map(|_| Err(error.into())),
    };
    let parts = input.into_parts();
    let ids = match reader
        .point_ids(parts.value.device_id, &parts.retention)
        .await
    {
        Ok(ids) => ids,
        Err(error) => return parts.retention.wrap(Err(topology::failure(error))),
    };
    let result = state.point_commands.delete_points(ids).await;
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
    state: Data<ManagementServices>,
    context: RequestContext,
) -> RequestInput<WebResult<WebResponse<ControlOperationResponse>>> {
    let input = body.into_inner().map(|payload| {
        let caller = control::caller(
            context,
            "control",
            payload.idempotency_key,
            payload.timeout_ms,
            payload.expected_configuration_revision,
            ControlTargetExpectation {
                channel_id: payload.expected_channel_id,
                device_id: payload.expected_device_id,
            },
        )?;
        Ok::<_, WebError>((
            ControlRequest::PointWrite {
                point_id: payload.point_id,
                value: ControlValue::Json(payload.value),
            },
            caller,
        ))
    });
    let input = match input.transpose() {
        Ok(value) => value,
        Err(error) => return error.map(Err),
    };
    control::submit_response(state.control_operations.submit_control(input).await)
}

/// Keep the operator capability and route policy identical.
pub(super) fn execution_rule() -> Result<Box<dyn PermRule>, RBACError> {
    Ok(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
        .or(has_resource_operation(EntityType::Point, Operation::Write)?)
        .or(has_scope("point:write")?))
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/point/point/mod.rs"]
mod receiving_tests;
