pub(super) mod receiver;

use super::topology;

use crate::{
    extractors::{
        query::{page_sort, page_window},
        ValidatedJson, ValidatedPath, ValidatedQuery,
    },
    ingress::{decode::copy_for_validation, RequestArrival},
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{error::WebError, WebResponse, WebResult},
    DriverTemplateReads, ManagementServices,
};
use actix_multipart::Multipart;
use actix_web::{http::Method, web};
use ng_gateway_contracts::management::device::{
    DevicePageRequest, DevicePageView, DeviceUpdateRequest, DeviceUpdateView,
};
use ng_gateway_domain::{
    domain::{
        action::NewAction,
        common::{BatchDeletePayload, ClearByChannelPayload, PathId},
        device::{ChangeDeviceStatus, DeviceInfo, DevicePageQuery, NewDevice, UpdateDevice},
        import::{CommitResult, ImportPreview, PreparedActionCommit, PreparedPointCommit},
        point::NewPoint,
    },
    enums::common::{EntityType, Operation},
    error::{rbac::RBACError, NGResult},
    ports::topology::DeviceRead,
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::admission::DataLease;
use ng_gateway_sdk::ui_schema::{FlattenEntity, ParsedDriverTemplate, RowMappingContext};
use std::collections::BTreeMap;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/device";

async fn require_unique_name(
    state: &ManagementServices,
    name: &str,
    excluded: Option<i32>,
) -> WebResult<()> {
    if state
        .configuration_conflicts()?
        .device_name_exists(name, excluded)
        .await?
    {
        return Err(WebError::BadRequest(
            "duplicate entity for username, email, or phone".into(),
        ));
    }
    Ok(())
}

pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        "",
        web::post().to(crate::response::handler::RetainedHandler(create)),
    )
    .route(
        "",
        web::put().to(crate::response::handler::RetainedHandler(update)),
    )
    .route(
        "/page",
        web::get().to(crate::response::handler::RetainedHandler(page)),
    )
    .route(
        "/detail/{id}",
        web::get().to(crate::response::handler::RetainedHandler(get_by_id)),
    )
    .route(
        "/change-status",
        web::put().to(crate::response::handler::RetainedHandler(change_status)),
    )
    .route(
        "/batch-delete",
        web::post().to(crate::response::handler::RetainedHandler(batch_delete)),
    )
    .route(
        "/clear",
        web::post().to(crate::response::handler::RetainedHandler(clear)),
    )
    .route(
        "/{id}",
        web::delete().to(crate::response::handler::RetainedHandler(delete)),
    )
    .route(
        "{id}/import-point-preview",
        web::post().to(crate::response::handler::RetainedHandler(
            import_point_preview,
        )),
    )
    .route(
        "{id}/import-point-commit",
        web::post().to(crate::response::handler::RetainedHandler(
            import_point_commit,
        )),
    )
    .route(
        "{id}/import-action-preview",
        web::post().to(crate::response::handler::RetainedHandler(
            import_action_preview,
        )),
    )
    .route(
        "{id}/import-action-commit",
        web::post().to(crate::response::handler::RetainedHandler(
            import_action_commit,
        )),
    );
}

#[instrument(name = "init-device-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
) -> NGResult<(), RBACError> {
    let rules = vec![
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/page"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Device, Operation::Read)?)
                .or(has_scope("device:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/detail/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Device, Operation::Read)?)
                .or(has_scope("device:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Device,
                    Operation::Create,
                )?)
                .or(has_scope("device:create")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Device,
                    Operation::Write,
                )?)
                .or(has_scope("device:write")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Device,
                    Operation::Delete,
                )?)
                .or(has_scope("device:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/batch-delete"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Device,
                    Operation::Delete,
                )?)
                .or(has_scope("device:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/clear"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Device,
                    Operation::Delete,
                )?)
                .or(has_scope("device:delete")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/change-status"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Device,
                    Operation::Write,
                )?)
                .or(has_scope("device:write")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/import-point-preview"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Device,
                    Operation::ReadPoint,
                )?)
                .or(has_scope("device:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/import-point-commit"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Device,
                    Operation::WritePoint,
                )?)
                .or(has_scope("device:write")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/import-action-preview"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Device, Operation::Read)?)
                .or(has_scope("device:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/import-action-commit"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Device,
                    Operation::Write,
                )?)
                .or(has_scope("device:write")?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Device module RBAC rules initialized successfully");
    Ok(())
}

/// Retrieve a device page with a decimal total and an optional exact channel filter.
pub async fn page(
    params: ValidatedQuery<DevicePageRequest>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<DevicePageView>>> {
    let parts = params.into_inner().into_parts();
    match page_query(parts.value, parts.retention.storage_credit()) {
        Ok(query) => {
            state
                .topology
                .devices(
                    parts.retention.wrap(DeviceRead::Page(query)),
                    receiver::receive_page,
                )
                .await
        }
        Err(error) => parts.retention.wrap(Err(error)),
    }
}

/// Validate paging before opening a database connection.
fn page_query(params: DevicePageRequest, receiving: &DataLease) -> WebResult<DevicePageQuery> {
    Ok(DevicePageQuery {
        window: page_window(params.window(), receiving)?,
        device_name: params.device_name,
        device_type: params.device_type,
        channel_id: params.channel_id,
        status: params.status,
        sort: page_sort(params.sort_by, params.sort_order),
    })
}
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    arrival: RequestArrival,
    state: web::Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<DeviceInfo>>>> {
    let input = arrival.fixed(())?.map(|()| DeviceRead::Detail(req.id));
    Ok(state
        .topology
        .devices(input, receiver::receive_detail)
        .await)
}

pub async fn create(
    device: ValidatedJson<NewDevice>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = device.into_inner();
    let validation = async {
        let checked = copy_for_validation(&input)?;
        require_unique_name(&state, &checked.device_name, None).await
    }
    .await;
    if let Err(error) = validation {
        return input.map(|_| Err(error));
    }
    let result = {
        let input = match input.singleton().transpose() {
            Ok(input) => input,
            Err(error) => return error.map(|_| Err(WebError::TooManyRequests)),
        };
        state.device_commands.create_devices(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

pub async fn update(
    device: ValidatedJson<DeviceUpdateRequest>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<DeviceUpdateView>>> {
    let input = device.into_inner();
    let validation = async {
        let checked = copy_for_validation(&input)?;
        require_unique_name(&state, &checked.device_name, Some(checked.id)).await
    }
    .await;
    if let Err(error) = validation {
        return input.map(|_| Err(error));
    }
    let result = {
        let command = input.map(|request| UpdateDevice {
            id: request.id,
            channel_id: request.channel_id,
            device_name: request.device_name,
            device_type: request.device_type,
            driver_config: topology::nullable_update(request.driver_config),
        });
        let input = match command.singleton().transpose() {
            Ok(input) => input,
            Err(error) => return error.map(|_| Err(WebError::TooManyRequests)),
        };
        state.device_commands.update_devices(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(DeviceUpdateView(true)))
            .map_err(WebError::from)
    })
}

pub async fn delete(
    params: ValidatedPath<PathId>,
    state: web::Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = match arrival.fixed(params.id)?.singleton().transpose() {
        Ok(input) => input,
        Err(error) => return Ok(error.map(|_| Err(WebError::TooManyRequests))),
    };
    let result = state.device_commands.delete_devices(input).await;
    Ok(result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    }))
}

/// Batch delete devices by IDs
///
/// # Endpoint
/// `POST /api/device/batch-delete`
///
/// # Authorization
/// Requires `system_admin` role or device delete permission
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
pub async fn batch_delete(
    payload: ValidatedJson<BatchDeletePayload>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .device_commands
        .delete_devices(payload.into_inner().map(|payload| payload.ids))
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

pub async fn change_status(
    req: ValidatedJson<ChangeDeviceStatus>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = req.into_inner();
    let reader = match state.topology.reader() {
        Ok(reader) => reader,
        Err(error) => return input.map(|_| Err(error.into())),
    };
    match reader.device_exists(input.id).await {
        Ok(true) => {}
        Ok(false) => return input.map(|_| Err(WebError::NotFound(EntityType::Device.to_string()))),
        Err(error) => return input.map(|_| Err(error.into())),
    }
    state
        .device_commands
        .change_device_status(input)
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Clear all devices for a given channel
///
/// # Endpoint
/// `POST /api/device/clear`
///
/// # Authorization
/// Requires `system_admin` role or device delete permission
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
pub async fn clear(
    payload: ValidatedJson<ClearByChannelPayload>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = payload.into_inner();
    let reader = match state.topology.reader() {
        Ok(reader) => reader,
        Err(error) => return input.map(|_| Err(error.into())),
    };
    let parts = input.into_parts();
    let ids = match reader
        .device_ids(parts.value.channel_id, &parts.retention)
        .await
    {
        Ok(ids) => ids,
        Err(error) => return parts.retention.wrap(Err(topology::failure(error))),
    };
    let result = state.device_commands.delete_devices(ids).await;
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Import point template preview
///
/// # Endpoint
/// `POST /api/device/{id}/import-point-preview`
///
/// # Authorization
/// Requires `system_admin` role
/// Device read permission on the Device resource type
///
/// # Returns
/// - `WebResult<WebResponse<ImportPreview>>`: Preview of imported points on success
///   or appropriate error response
pub async fn import_point_preview(
    params: ValidatedPath<PathId>,
    mut multipart: Multipart,
    templates: web::Data<DriverTemplateReads>,
    imports: web::Data<crate::api::boot::import::transport::Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ImportPreview>>>> {
    let driver = templates
        .repository()?
        .device_template(params.id)
        .await
        .map_err(ng_gateway_domain::error::NGError::from)?;

    let uploaded = imports.upload(&arrival, &mut multipart).await?;
    let driver_type = driver.driver_type;
    let source_type = driver_type.clone();
    let prepared = imports
        .prepare(
            &arrival,
            uploaded,
            driver.metadata,
            source_type,
            FlattenEntity::Point,
            move |parsed, limits, check| -> WebResult<ImportPreview> {
                let ParsedDriverTemplate {
                    metadata,
                    template,
                    rows,
                } = parsed;

                // Validate and normalize rows
                let total = rows.len();
                let validation = template
                    .validate_and_normalize_rows(rows, &metadata.locale, limits, &mut *check)
                    .map_err(crate::api::boot::import::transport::parse_error)?;
                let (valids, errors, warn_count) =
                    (validation.rows, validation.errors, validation.summary.warn);

                // Semantics:
                // - `valids` contains rows that passed all field-level validation.
                // - Any row that failed validation is excluded from `valids`, regardless of how many
                //   `FieldError`s it produced.
                // Therefore:
                // - `valid` should be the number of rows in `valids`.
                // - `invalid` should be `total - valid`, which is the number of rows that had at least one error.
                let valid_count = valids.len();

                Ok(ImportPreview {
                    total_rows: total,
                    valid: valid_count,
                    invalid: total.saturating_sub(valid_count),
                    warn: warn_count,
                    errors: errors.into_iter().take(50).collect(),
                })
            },
        )
        .await;
    Ok(prepared.map(|result| result.map(WebResponse::ok)))
}

/// Import point template and commit
///
/// # Endpoint
/// `POST /api/device/{id}/import-point-commit`
///
/// # Authorization
/// Requires `system_admin` role
/// Device write permission on the Device resource type
///
/// # Returns
/// - `WebResult<WebResponse<CommitResult>>`: Result of import and commit on success
///   or appropriate error response
pub async fn import_point_commit(
    params: ValidatedPath<PathId>,
    mut multipart: Multipart,
    state: web::Data<ManagementServices>,
    templates: web::Data<DriverTemplateReads>,
    arrival: RequestArrival,
    imports: web::Data<crate::api::boot::import::transport::Service>,
) -> WebResult<RequestInput<WebResult<WebResponse<CommitResult>>>> {
    let driver = templates
        .repository()?
        .device_template(params.id)
        .await
        .map_err(super::import::commit_template_error)?;

    let uploaded = imports.upload(&arrival, &mut multipart).await?;
    let entity_id = params.id;
    let driver_type = driver.driver_type;
    let source_type = driver_type.clone();
    let prepared = imports
        .prepare(
            &arrival,
            uploaded,
            driver.metadata,
            source_type,
            FlattenEntity::Point,
            move |parsed, limits, check| -> WebResult<PreparedPointCommit> {
                let ParsedDriverTemplate {
                    metadata,
                    template,
                    rows,
                } = parsed;

                let locale = metadata.locale.clone();

                let total_rows = rows.len();
                let (valids, errors, warn_count) =
                    super::import::validate_for_commit(&template, rows, &locale, limits, check)?;
                let valid_count = valids.len();

                let points: Vec<NewPoint> = template
                    .map_to_domain(
                        valids,
                        RowMappingContext {
                            entity_id,
                            driver_type: driver_type.clone(),
                            locale,
                        },
                    )
                    .map_err(|e| WebError::UnprocessableEntity(e.to_string()))?;

                Ok(PreparedPointCommit {
                    total_rows,
                    warn_count,
                    valid_count,
                    points,
                    errors,
                })
            },
        )
        .await;
    let prepared = match prepared.transpose() {
        Ok(prepared) => prepared,
        Err(error) => return Ok(error.map(Err)),
    };

    let parts = prepared.into_parts();
    let prepared = parts.value;
    let num_points = prepared.points.len();
    let input = parts.retention.wrap(prepared.points);
    let result = state.point_commands.create_points(input).await;
    Ok(result.map(|result| {
        result
            .map(|()| {
                WebResponse::ok(CommitResult {
                    total_rows: prepared.total_rows,
                    valid: prepared.valid_count,
                    invalid: prepared.total_rows.saturating_sub(prepared.valid_count),
                    warn: prepared.warn_count,
                    inserted: num_points,
                    errors: prepared.errors,
                })
            })
            .map_err(WebError::from)
    }))
}

/// Import action template preview
///
/// # Endpoint
/// `POST /api/device/{id}/import-action-preview`
///
/// # Authorization
/// Requires `system_admin` role
/// Device read permission on the Device resource type
///
/// # Returns
/// - `WebResult<WebResponse<ImportPreview>>`: Preview of imported actions on success
///   or appropriate error response
pub async fn import_action_preview(
    params: ValidatedPath<PathId>,
    mut multipart: Multipart,
    templates: web::Data<DriverTemplateReads>,
    imports: web::Data<crate::api::boot::import::transport::Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ImportPreview>>>> {
    let driver = templates
        .repository()?
        .device_template(params.id)
        .await
        .map_err(ng_gateway_domain::error::NGError::from)?;

    let uploaded = imports.upload(&arrival, &mut multipart).await?;
    let driver_type = driver.driver_type;
    let source_type = driver_type.clone();
    let prepared = imports
        .prepare(
            &arrival,
            uploaded,
            driver.metadata,
            source_type,
            FlattenEntity::Action,
            move |parsed, limits, check| -> WebResult<ImportPreview> {
                let ParsedDriverTemplate {
                    metadata,
                    template,
                    rows,
                } = parsed;

                let total = rows.len();
                let validation = template
                    .validate_and_normalize_rows(rows, &metadata.locale, limits, &mut *check)
                    .map_err(crate::api::boot::import::transport::parse_error)?;
                let (valids, errors, warn_count) =
                    (validation.rows, validation.errors, validation.summary.warn);

                // Same semantics as point preview:
                // - `valids` contains only rows without field-level errors.
                // - `valid` is the number of such rows; `invalid` is the remaining rows.
                let valid_count = valids.len();

                Ok(ImportPreview {
                    total_rows: total,
                    valid: valid_count,
                    invalid: total.saturating_sub(valid_count),
                    warn: warn_count,
                    errors: errors.into_iter().take(50).collect(),
                })
            },
        )
        .await;
    Ok(prepared.map(|result| result.map(WebResponse::ok)))
}

/// Import action template and commit (aggregate parameters by action name/command)
///
/// # Endpoint
/// `POST /api/device/{id}/import-action-commit`
///
/// # Authorization
/// Requires `system_admin` role
/// Device write permission on the Device resource type
///
/// # Returns
/// - `WebResult<WebResponse<CommitResult>>`: Result of import and commit on success
///   or appropriate error response
pub async fn import_action_commit(
    params: ValidatedPath<PathId>,
    mut multipart: Multipart,
    state: web::Data<ManagementServices>,
    templates: web::Data<DriverTemplateReads>,
    arrival: RequestArrival,
    imports: web::Data<crate::api::boot::import::transport::Service>,
) -> WebResult<RequestInput<WebResult<WebResponse<CommitResult>>>> {
    let driver = templates
        .repository()?
        .device_template(params.id)
        .await
        .map_err(super::import::commit_template_error)?;

    let uploaded = imports.upload(&arrival, &mut multipart).await?;
    let entity_id = params.id;
    let driver_type = driver.driver_type;
    let source_type = driver_type.clone();
    let prepared = imports
        .prepare(
            &arrival,
            uploaded,
            driver.metadata,
            source_type,
            FlattenEntity::Action,
            move |parsed, limits, check| -> WebResult<PreparedActionCommit> {
                let ParsedDriverTemplate {
                    metadata,
                    template,
                    rows,
                } = parsed;

                let locale = metadata.locale.clone();

                let total_rows = rows.len();
                let (valids, errors, warn_count) =
                    super::import::validate_for_commit(&template, rows, &locale, limits, check)?;
                let valid_count = valids.len();

                // Map each row to NewAction (single parameter)
                let per_row_actions: Vec<NewAction> = template
                    .map_to_domain(
                        valids,
                        RowMappingContext {
                            entity_id,
                            driver_type: driver_type.clone(),
                            locale,
                        },
                    )
                    .map_err(|e| WebError::UnprocessableEntity(e.to_string()))?;

                // Aggregate parameters by (name, command)
                let mut grouped: BTreeMap<(String, String), NewAction> = BTreeMap::new();
                for a in per_row_actions.into_iter() {
                    let key = (a.name.clone(), a.command.clone());
                    if let Some(existing) = grouped.get_mut(&key) {
                        existing.inputs.0.extend(a.inputs.0);
                    } else {
                        grouped.insert(key, a);
                    }
                }
                let actions: Vec<NewAction> = grouped.into_values().collect();

                Ok(PreparedActionCommit {
                    total_rows,
                    warn_count,
                    valid_count,
                    actions,
                    errors,
                })
            },
        )
        .await;
    let prepared = match prepared.transpose() {
        Ok(prepared) => prepared,
        Err(error) => return Ok(error.map(Err)),
    };

    let parts = prepared.into_parts();
    let prepared = parts.value;
    let num_actions = prepared.actions.len();
    let input = parts.retention.wrap(prepared.actions);
    let result = state.action_commands.create_actions(input).await;
    Ok(result.map(|result| {
        result
            .map(|()| {
                WebResponse::ok(CommitResult {
                    total_rows: prepared.total_rows,
                    valid: prepared.valid_count,
                    invalid: prepared.total_rows.saturating_sub(prepared.valid_count),
                    warn: prepared.warn_count,
                    inserted: num_actions,
                    errors: prepared.errors,
                })
            })
            .map_err(WebError::from)
    }))
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/device/owned_system.rs"]
pub(super) mod fixture;

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/device/device.rs"]
mod receiving_tests;
