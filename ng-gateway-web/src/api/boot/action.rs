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
        action::{ActionInfo, ActionPageParams, NewAction, UpdateAction},
        common::{BatchDeletePayload, ClearByDevicePayload, PageResult, PathId, SortParams},
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::action::ActionRepository;
use sea_orm::IntoActiveModel;
use tracing::{info, instrument};

use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};

pub(super) const ROUTER_PREFIX: &str = "/action";

/// Configure action routes
///
/// # Description
/// Registers all action management endpoints with the Actix web service
///
/// # Routes
/// - GET `/list`: Retrieve a list of all actions
/// - GET `/page`: Retrieve paginated list of actions
/// - GET `/detail/{id}`: Retrieve action details by ID
/// - POST `/create`: Create a new action
/// - PUT `/update`: Update action information
/// - DELETE `/delete/{id}`: Delete action
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig, limits: ApiJsonLimits) {
    cfg.route("", web::post().to(create))
        .route("", web::put().to(update))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/by-device/{id}", web::get().to(list_by_device))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/batch-delete", web::post().to(batch_delete))
        .route("/clear", web::post().to(clear))
        .service(
            web::resource("/{id}/debug")
                .app_data(limits.control)
                .route(web::post().to(debug)),
        )
        .route("/{id}", web::delete().to(delete));
}

/// Initialize RBAC rules for action module
///
/// # Description
/// Sets up role-based access control rules for the action management endpoints
///
/// # Parameters
/// - `router_prefix`: Base URL prefix for all routes
/// - `perm_checker`: Permission checker instance for registering rules
///
/// # Returns
/// - `WebResult<()>`: Success or error result
#[inline]
#[instrument(name = "init-action-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    let rules = vec![
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/detail/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Action, Operation::Read)?)
                .or(has_scope("action:read")?),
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
                .or(has_resource_operation(EntityType::Action, Operation::Read)?)
                .or(has_scope("action:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/by-device/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Action, Operation::Read)?)
                .or(has_scope("action:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Action,
                    Operation::Create,
                )?)
                .or(has_scope("action:create")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Action,
                    Operation::Write,
                )?)
                .or(has_scope("action:write")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Action,
                    Operation::Delete,
                )?)
                .or(has_scope("action:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/batch-delete"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Action,
                    Operation::Delete,
                )?)
                .or(has_scope("action:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/clear"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Action,
                    Operation::Delete,
                )?)
                .or(has_scope("action:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/debug"),
            execution_rule()?,
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Action module RBAC rules initialized successfully");
    Ok(())
}

/// Preserve ACTION404 while retaining complete Info decode errors through response output.
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ActionInfo>>>> {
    let input = arrival.fixed(())?;
    let selected = match ActionRepository::detail(req.id, input.storage_credit()).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            return Ok(input.map(|()| Err(WebError::NotFound(EntityType::Action.to_string()))))
        }
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_detail(selected, input))
}

/// Receive every selected action in the original id ASC list order.
async fn list(
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<ActionInfo>>>>> {
    let input = arrival.fixed(())?;
    let selected = match ActionRepository::list(input.storage_credit()).await {
        Ok(value) => value,
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_list(selected, input))
}

/// Preserve page query input ownership and original page-specific filtering/order.
async fn page(
    params: ValidatedQuery<ActionPageParams>,
) -> RequestInput<WebResult<WebResponse<PageResult<ActionInfo>>>> {
    let input = params.into_inner();
    let receiving = input.context();
    let selected = input
        .then(|params| async { ActionRepository::page(params, receiving.storage_credit()).await })
        .await;
    match selected.transpose() {
        Ok(selected) => {
            let parts = selected.into_parts();
            receiver::receive_page(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
}

/// Receive the original by-device result, including an empty list for an absent device.
pub async fn list_by_device(
    path: ValidatedPath<PathId>,
    sort: ValidatedQuery<SortParams>,
) -> RequestInput<WebResult<WebResponse<Vec<ActionInfo>>>> {
    let input = sort.into_inner();
    let receiving = input.context();
    let selected = input
        .then(|sort| async move {
            ActionRepository::by_device(path.id, sort, receiving.storage_credit()).await
        })
        .await;
    match selected.transpose() {
        Ok(selected) => {
            let parts = selected.into_parts();
            receiver::receive_list(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
}

/// Create a new action
///
/// # Endpoint
/// `POST /api/action/create`
///
/// # Authorization
/// Requires `system_admin` role
/// Action create permission on the Action resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When action data is invalid
pub async fn create(
    action: ValidatedJson<NewAction>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = action.into_inner();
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
        state.gateway.create_actions(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Update an existing action
///
/// # Endpoint
/// `PUT /api/action/update`
///
/// # Authorization
/// Requires `system_admin` role
/// Action write permission on the Action resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When action data is invalid
/// - Not Found (404): When action is not found
/// - Internal Server Error (500): When action update fails
pub async fn update(
    action: ValidatedJson<UpdateAction>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = action.into_inner();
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
        state.gateway.update_actions(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Delete an existing action
///
/// # Endpoint
/// `DELETE /api/action/delete/{id}`
///
/// # Authorization
/// Requires `system_admin` role
/// Action delete permission on the Action resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Not Found (404): When action is not found
/// - Internal Server Error (500): When action delete fails
pub async fn delete(
    params: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = match arrival.fixed(params.id)?.singleton().transpose() {
        Ok(input) => input,
        Err(error) => return Ok(error.map(|_| Err(WebError::TooManyRequests))),
    };
    let result = state.gateway.delete_actions(input).await;
    Ok(result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    }))
}

/// Action intent must retain the same idempotency key across retries.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct DebugPayload {
    expected_channel_id: Option<i32>,
    expected_device_id: Option<i32>,
    params: serde_json::Value,
    idempotency_key: String,
    timeout_ms: Option<u64>,
    expected_configuration_revision: Option<String>,
}

#[instrument(name = "action-debug", skip_all)]
pub async fn debug(
    path: ValidatedPath<PathId>,
    body: RequestJson<DebugPayload>,
    state: web::Data<Arc<AppState>>,
    context: RequestContext,
) -> RequestInput<WebResult<WebResponse<ng_gateway_models::domain::control::ControlOperation>>> {
    let input = body.into_inner().map(|body| {
        let caller = super::control::caller(
            context,
            "control",
            body.idempotency_key,
            body.timeout_ms,
            body.expected_configuration_revision,
            ng_gateway_models::domain::control_request::ControlTargetExpectation {
                channel_id: body.expected_channel_id,
                device_id: body.expected_device_id,
            },
        )?;
        Ok::<_, WebError>((
            ng_gateway_models::domain::control_request::ControlRequest::Action {
                action_id: path.id,
                params: body.params,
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

/// Batch delete actions by IDs
///
/// # Endpoint
/// `POST /api/action/batch-delete`
///
/// # Authorization
/// Requires `system_admin` role or action delete permission
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
pub async fn batch_delete(
    payload: ValidatedJson<BatchDeletePayload>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .gateway
        .delete_actions(payload.into_inner().map(|payload| payload.ids))
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Clear all actions for a given device
///
/// # Endpoint
/// `POST /api/action/clear`
///
/// # Authorization
/// Requires `system_admin` role or action delete permission
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
pub async fn clear(
    payload: ValidatedJson<ClearByDevicePayload>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = payload.into_inner();
    let ids = match ActionRepository::find_ids_by_device_id(input.device_id).await {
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
    let result = state.gateway.delete_actions(ids).await;
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Keep the operator capability and route policy identical.
pub(super) fn execution_rule() -> Result<Box<dyn PermRule>, RBACError> {
    Ok(
        has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_resource_operation(
            EntityType::Action,
            Operation::DoAction,
        )?),
    )
}

decode_json_object!(DebugPayload, true, {
    F0 / expected_channel_id: Option<i32> => "expectedChannelId", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / expected_device_id: Option<i32> => "expectedDeviceId", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / params: serde_json::Value => "params", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / idempotency_key: String => "idempotencyKey", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / expected_configuration_revision: Option<String> => "expectedConfigurationRevision", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/action/action.rs"]
mod receiving_tests;
