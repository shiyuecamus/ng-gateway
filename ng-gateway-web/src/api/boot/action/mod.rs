use serde::de::Error as DeserializeError;
use serde_json::Value;
use web::{Data, ServiceConfig};
mod receiver;

use super::control::projection::ControlOperationResponse;
use crate::{
    api::boot::control,
    extractors::{
        query::{page_sort, page_window},
        ValidatedJson, ValidatedPath, ValidatedQuery,
    },
    ingress::{self, decode::copy_for_validation, ApiJsonLimits, RequestArrival, RequestJson},
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{error::WebError, handler, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{http::Method, web};
use ng_gateway_contracts::management::{
    action::{
        ActionCreateRequest, ActionCreateView, ActionDetailRequest, ActionDetailView,
        ActionListRequest, ActionListView, ActionPageRequest, ActionPageView, ActionParameter,
        ActionUpdateRequest, ActionUpdateView,
    },
    topology::{BatchDeleteRequest, ClearByDeviceRequest},
};
use ng_gateway_domain::{
    domain::{
        action::{ActionPageQuery, NewAction, Parameter, Parameters, UpdateAction},
        common::PathId,
        control_request::{ControlRequest, ControlTargetExpectation},
    },
    enums::common::{EntityType, Operation},
    error::{rbac::RBACError, storage::StorageError},
    lifecycle::ApplicationReadiness,
    ports::action::{ActionRead, ActionReader, ActionRows},
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::{
    admission::DataLease,
    allocation::{Buffer, Shared},
};
use std::sync::Arc;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/action";

/// Action reads share the installed SQLite owner and original HTTP readiness.
pub(crate) struct ActionReads {
    repository: Arc<dyn ActionReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl ActionReads {
    pub(crate) fn new(
        repository: Arc<dyn ActionReader>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self {
            repository,
            readiness,
        }
    }

    fn repository(&self) -> Result<&dyn ActionReader, StorageError> {
        if self.readiness.is_ready() {
            Ok(self.repository.as_ref())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }

    async fn require_unique_command(
        &self,
        device_id: i32,
        command: &str,
        excluded: Option<i32>,
    ) -> WebResult<()> {
        if self
            .repository()?
            .command_exists(device_id, command, excluded)
            .await?
        {
            return Err(WebError::BadRequest(
                "duplicate entity for device ID and command".into(),
            ));
        }
        Ok(())
    }

    async fn receive<T>(
        &self,
        request: RequestInput<ActionRead>,
        render: impl Fn(&dyn ActionRows, RequestInput<()>) -> RequestInput<WebResult<T>>,
    ) -> RequestInput<WebResult<T>> {
        let repository = match self.repository() {
            Ok(repository) => repository,
            Err(error) => return request.map(|_| Err(error.into())),
        };
        let parts = request.into_parts();
        let retention = parts.retention;
        let detail = matches!(&parts.value, ActionRead::Detail(_));
        let mut response = None;
        let selected = repository
            .read(parts.value, &retention, &mut |rows| {
                let input = retention.clone().wrap(());
                response = Some(match rows {
                    Some(rows) => render(rows, input),
                    None if detail => {
                        input.map(|()| Err(WebError::NotFound(EntityType::Action.to_string())))
                    }
                    None => input.map(|()| Err(StorageError::StorageUnavailable.into())),
                });
            })
            .await;
        match selected {
            Err(error) => retention.wrap(Err(receiver::failure(error))),
            Ok(()) => response
                .unwrap_or_else(|| retention.wrap(Err(StorageError::StorageUnavailable.into()))),
        }
    }
}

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
pub(crate) fn configure_routes(cfg: &mut ServiceConfig, limits: ApiJsonLimits) {
    cfg.route("", web::post().to(handler::RetainedHandler(create)))
        .route("", web::put().to(handler::RetainedHandler(update)))
        .route("/list", web::get().to(handler::RetainedHandler(list)))
        .route("/page", web::get().to(handler::RetainedHandler(page)))
        .route(
            "/by-device/{id}",
            web::get().to(handler::RetainedHandler(list_by_device)),
        )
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
            web::resource("/{id}/debug")
                .app_data(limits.control)
                .route(web::post().to(handler::RetainedHandler(debug))),
        )
        .route("/{id}", web::delete().to(handler::RetainedHandler(delete)));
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
#[instrument(name = "init-action-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
async fn get_by_id(
    req: ValidatedPath<ActionDetailRequest>,
    arrival: RequestArrival,
    reads: Data<ActionReads>,
) -> WebResult<RequestInput<WebResult<WebResponse<ActionDetailView>>>> {
    let input = arrival.fixed(())?.map(|()| ActionRead::Detail(req.id));
    Ok(reads.receive(input, receiver::receive_detail).await)
}

/// Receive every selected action in the original id ASC list order.
async fn list(
    arrival: RequestArrival,
    reads: Data<ActionReads>,
) -> WebResult<RequestInput<WebResult<WebResponse<ActionListView>>>> {
    let input = arrival.fixed(())?.map(|()| ActionRead::List);
    Ok(reads.receive(input, receiver::receive_list).await)
}

/// Preserve page query input ownership and original page-specific filtering/order.
async fn page(
    params: ValidatedQuery<ActionPageRequest>,
    reads: Data<ActionReads>,
) -> RequestInput<WebResult<WebResponse<ActionPageView>>> {
    let parts = params.into_inner().into_parts();
    match page_query(parts.value, parts.retention.storage_credit()) {
        Ok(query) => {
            reads
                .receive(
                    parts.retention.wrap(ActionRead::Page(query)),
                    receiver::receive_page,
                )
                .await
        }
        Err(error) => parts.retention.wrap(Err(error)),
    }
}

/// Validate paging before opening a database connection.
fn page_query(params: ActionPageRequest, receiving: &DataLease) -> WebResult<ActionPageQuery> {
    Ok(ActionPageQuery {
        window: page_window(params.window(), receiving)?,
        name: params.name,
        command: params.command,
        device_id: params.device_id,
        sort: page_sort(params.sort_by, params.sort_order),
    })
}

/// Receive the original by-device result, including an empty list for an absent device.
async fn list_by_device(
    path: ValidatedPath<PathId>,
    sort: ValidatedQuery<ActionListRequest>,
    reads: Data<ActionReads>,
) -> RequestInput<WebResult<WebResponse<ActionListView>>> {
    let input = sort.into_inner().map(|sort| ActionRead::ByDevice {
        device_id: path.id,
        sort: page_sort(sort.sort_by, sort.sort_order),
    });
    reads.receive(input, receiver::receive_list).await
}

/// Move every driver-owned JSON value while separately admitting the receiving parameter buffer.
fn command_parameters(
    values: Vec<ActionParameter>,
    receiving: &Shared<DataLease>,
) -> WebResult<Parameters> {
    let mut parameters = Buffer::try_with_capacity(receiving.budget(), values.len())
        .map_err(ingress::input_error)?;
    for value in values {
        parameters
            .try_push_with(|| Parameter {
                name: value.name,
                key: value.key,
                data_type: value.data_type,
                required: value.required,
                default_value: value.default_value,
                max_value: value.max_value,
                min_value: value.min_value,
                transform_data_type: value.transform_data_type,
                transform_scale: value.transform_scale,
                transform_offset: value.transform_offset,
                transform_negate: value.transform_negate,
                driver_config: value.driver_config,
            })
            .map_err(ingress::input_error)?;
    }
    parameters
        .transfer(receiving)
        .map(Parameters)
        .map_err(ingress::input_error)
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
    action: ValidatedJson<ActionCreateRequest>,
    state: Data<ManagementServices>,
    reads: Data<ActionReads>,
) -> RequestInput<WebResult<WebResponse<ActionCreateView>>> {
    let input = action.into_inner();
    let validation = async {
        let checked = copy_for_validation(&input)?;
        reads
            .require_unique_command(checked.device_id, &checked.command, None)
            .await
    }
    .await;
    if let Err(error) = validation {
        return input.map(|_| Err(error));
    }
    let result = {
        let original = input.storage_credit().clone();
        let command = input.map(|request| -> WebResult<NewAction> {
            Ok(NewAction {
                device_id: request.device_id,
                name: request.name,
                command: request.command,
                inputs: command_parameters(request.inputs, &original)?,
            })
        });
        let command = match command.transpose() {
            Ok(input) => input,
            Err(error) => return error.map(Err),
        };
        let input = match command.singleton().transpose() {
            Ok(input) => input,
            Err(error) => return error.map(|_| Err(WebError::TooManyRequests)),
        };
        state.action_commands.create_actions(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(ActionCreateView(true)))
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
    action: ValidatedJson<ActionUpdateRequest>,
    state: Data<ManagementServices>,
    reads: Data<ActionReads>,
) -> RequestInput<WebResult<WebResponse<ActionUpdateView>>> {
    let input = action.into_inner();
    let validation = async {
        let checked = copy_for_validation(&input)?;
        reads
            .require_unique_command(checked.device_id, &checked.command, Some(checked.id))
            .await
    }
    .await;
    if let Err(error) = validation {
        return input.map(|_| Err(error));
    }
    let result = {
        let original = input.storage_credit().clone();
        let command = input.map(|request| -> WebResult<UpdateAction> {
            Ok(UpdateAction {
                id: request.id,
                device_id: request.device_id,
                name: request.name,
                command: request.command,
                inputs: command_parameters(request.inputs, &original)?,
            })
        });
        let command = match command.transpose() {
            Ok(input) => input,
            Err(error) => return error.map(Err),
        };
        let input = match command.singleton().transpose() {
            Ok(input) => input,
            Err(error) => return error.map(|_| Err(WebError::TooManyRequests)),
        };
        state.action_commands.update_actions(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(ActionUpdateView(true)))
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
    state: Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = match arrival.fixed(params.id)?.singleton().transpose() {
        Ok(input) => input,
        Err(error) => return Ok(error.map(|_| Err(WebError::TooManyRequests))),
    };
    let result = state.action_commands.delete_actions(input).await;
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
    params: Value,
    idempotency_key: String,
    timeout_ms: Option<u64>,
    expected_configuration_revision: Option<String>,
}

#[instrument(name = "action-debug", skip_all)]
async fn debug(
    path: ValidatedPath<PathId>,
    body: RequestJson<DebugPayload>,
    state: Data<ManagementServices>,
    context: RequestContext,
) -> RequestInput<WebResult<WebResponse<ControlOperationResponse>>> {
    let input = body.into_inner().map(|body| {
        let caller = control::caller(
            context,
            "control",
            body.idempotency_key,
            body.timeout_ms,
            body.expected_configuration_revision,
            ControlTargetExpectation {
                channel_id: body.expected_channel_id,
                device_id: body.expected_device_id,
            },
        )?;
        Ok::<_, WebError>((
            ControlRequest::Action {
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
    control::submit_response(state.control_operations.submit_control(input).await)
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
    payload: ValidatedJson<BatchDeleteRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .action_commands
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
    payload: ValidatedJson<ClearByDeviceRequest>,
    state: Data<ManagementServices>,
    reads: Data<ActionReads>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = payload.into_inner();
    let repository = match reads.repository() {
        Ok(repository) => repository,
        Err(error) => return input.map(|_| Err(error.into())),
    };
    let context = input.context();
    let ids = match repository
        .ids_by_device(input.map(|payload| payload.device_id))
        .await
    {
        Ok(ids) => ids,
        Err(error) => return context.map(|()| Err(receiver::failure(error))),
    };
    let result = state.action_commands.delete_actions(ids).await;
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
    F0 / expected_channel_id: Option<i32> => "expectedChannelId", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / expected_device_id: Option<i32> => "expectedDeviceId", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / params: Value => "params", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / idempotency_key: String => "idempotencyKey", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / expected_configuration_revision: Option<String> => "expectedConfigurationRevision", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/action/action/mod.rs"]
mod receiving_tests;
