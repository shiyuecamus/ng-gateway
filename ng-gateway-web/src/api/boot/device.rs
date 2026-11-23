pub(super) mod receiver;

use crate::extractors::{ValidatedJson, ValidatedPath, ValidatedQuery};
use crate::ingress::RequestArrival;
use crate::{
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_multipart::Multipart;
use actix_web::{http::Method, web};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, NGResult, WebResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{
    domain::{
        action::NewAction,
        common::{BatchDeletePayload, ClearByChannelPayload, PageResult, PathId},
        device::{ChangeDeviceStatus, DeviceInfo, DevicePageParams, NewDevice, UpdateDevice},
        import::{CommitResult, ImportPreview, PreparedActionCommit, PreparedPointCommit},
        point::NewPoint,
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::{
    channel::ChannelRepository, device::DeviceRepository, driver::DriverRepository,
};
use ng_gateway_sdk::ui_schema::{FlattenEntity, ParsedDriverTemplate, RowMappingContext};
use sea_orm::IntoActiveModel;
use std::{collections::BTreeMap, sync::Arc};
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/device";

pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("", web::post().to(create))
        .route("", web::put().to(update))
        .route("/page", web::get().to(page))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/change-status", web::put().to(change_status))
        .route("/batch-delete", web::post().to(batch_delete))
        .route("/clear", web::post().to(clear))
        .route("/{id}", web::delete().to(delete))
        .route(
            "{id}/import-point-preview",
            web::post().to(import_point_preview),
        )
        .route(
            "{id}/import-point-commit",
            web::post().to(import_point_commit),
        )
        .route(
            "{id}/import-action-preview",
            web::post().to(import_action_preview),
        )
        .route(
            "{id}/import-action-commit",
            web::post().to(import_action_commit),
        );
}

#[inline]
#[instrument(name = "init-device-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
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

pub async fn page(
    params: ValidatedQuery<DevicePageParams>,
) -> RequestInput<WebResult<WebResponse<PageResult<DeviceInfo>>>> {
    let input = params.into_inner();
    let receiving = input.context();
    let result = input
        .then(|params| async { DeviceRepository::page(params, receiving.storage_credit()).await })
        .await;
    match result.transpose() {
        Ok(snapshot) => {
            let parts = snapshot.into_parts();
            receiver::receive_page(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
}
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<DeviceInfo>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match DeviceRepository::detail(req.id, input.storage_credit()).await {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            return Ok(input.map(|()| Err(WebError::NotFound(EntityType::Device.to_string()))))
        }
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_detail(snapshot, input))
}

pub async fn create(
    device: ValidatedJson<NewDevice>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = device.into_inner();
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
        state.gateway.create_devices(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

pub async fn update(
    device: ValidatedJson<UpdateDevice>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = device.into_inner();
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
        state.gateway.update_devices(input).await
    };
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

pub async fn delete(
    params: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = match arrival.fixed(params.id)?.singleton().transpose() {
        Ok(input) => input,
        Err(error) => return Ok(error.map(|_| Err(WebError::TooManyRequests))),
    };
    let result = state.gateway.delete_devices(input).await;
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
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .gateway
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
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = req.into_inner();
    match DeviceRepository::find_by_id(input.id).await {
        Ok(Some(_)) => {}
        Ok(None) => return input.map(|_| Err(WebError::NotFound(EntityType::Device.to_string()))),
        Err(error) => return input.map(|_| Err(error.into())),
    }
    state
        .gateway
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
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = payload.into_inner();
    let ids = match DeviceRepository::find_ids_by_channel_id(input.channel_id).await {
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
    let result = state.gateway.delete_devices(ids).await;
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
    database: Option<web::Data<sea_orm::DatabaseConnection>>,
    imports: web::Data<crate::api::boot::import::transport::Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ImportPreview>>>> {
    let database = super::import::read_database(database).await?;
    let driver = DriverRepository::for_device(&database, params.id)
        .await
        .map_err(ng_gateway_error::NGError::from)?;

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
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
    imports: web::Data<crate::api::boot::import::transport::Service>,
) -> WebResult<RequestInput<WebResult<WebResponse<CommitResult>>>> {
    let device = match DeviceRepository::find_by_id(params.id).await? {
        Some(device) => device,
        None => return Err(WebError::NotFound(EntityType::Device.to_string())),
    };
    let channel = match ChannelRepository::find_by_id(device.channel_id).await? {
        Some(channel) => channel,
        None => return Err(WebError::NotFound(EntityType::Channel.to_string())),
    };

    let driver = DriverRepository::find_by_id(
        &ng_gateway_repository::get_db_connection().await?,
        channel.driver_id,
    )
    .await?
    .ok_or(WebError::NotFound(EntityType::Driver.to_string()))?;

    let uploaded = imports.upload(&arrival, &mut multipart).await?;
    let entity_id = device.id;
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
    let result = state.gateway.create_points(input).await;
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
    database: Option<web::Data<sea_orm::DatabaseConnection>>,
    imports: web::Data<crate::api::boot::import::transport::Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ImportPreview>>>> {
    let database = super::import::read_database(database).await?;
    let driver = DriverRepository::for_device(&database, params.id)
        .await
        .map_err(ng_gateway_error::NGError::from)?;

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
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
    imports: web::Data<crate::api::boot::import::transport::Service>,
) -> WebResult<RequestInput<WebResult<WebResponse<CommitResult>>>> {
    let device = match DeviceRepository::find_by_id(params.id).await? {
        Some(device) => device,
        None => return Err(WebError::NotFound(EntityType::Device.to_string())),
    };
    let channel = match ChannelRepository::find_by_id(device.channel_id).await? {
        Some(channel) => channel,
        None => return Err(WebError::NotFound(EntityType::Channel.to_string())),
    };

    let driver = DriverRepository::find_by_id(
        &ng_gateway_repository::get_db_connection().await?,
        channel.driver_id,
    )
    .await?
    .ok_or(WebError::NotFound(EntityType::Driver.to_string()))?;

    let uploaded = imports.upload(&arrival, &mut multipart).await?;
    let entity_id = device.id;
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
    let result = state.gateway.create_actions(input).await;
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
#[path = "../../../tests/unit/api/boot/device/owned_system.rs"]
pub(super) mod fixture;

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/device/device.rs"]
mod receiving_tests;
