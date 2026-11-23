pub(super) mod receiver;

use super::device::receiver as device_receiver;

use crate::extractors::{ValidatedJson, ValidatedPath, ValidatedQuery};
use crate::ingress::RequestArrival;
use crate::ingress::RequestJson;
use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_permission, has_resource_operation, has_scope},
    AppState,
};
use actix_multipart::Multipart;
use actix_web::{
    http::Method,
    web::{self, ServiceConfig},
};
use ng_gateway_common::{
    log::{control as log_control, control::LogOverrideScope},
    permission::NGPermChecker,
};
use ng_gateway_error::{rbac::RBACError, web::WebError, NGResult, WebResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{
    authentication::Permission,
    domain::{
        channel::{ChangeChannelStatus, ChannelInfo, ChannelPageParams, NewChannel, UpdateChannel},
        common::{PageResult, PathId, SortParams},
        configuration::ActivateRequest,
        device::{DeviceInfo, NewDevice},
        import::{
            CommitResult, DeviceGroup, DeviceRef, ImportPreview, PreparedDeviceCommit,
            PreparedDevicePointsCommit,
        },
        point::NewPoint,
        system_settings::{
            ChannelLogLevelView, ChannelLogOverrideView, SetChannelLogLevelRequest, TtlRange,
        },
    },
    entities::channel,
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::{
    channel::ChannelRepository, device::DeviceRepository, driver::DriverRepository,
};
use ng_gateway_sdk::ui_schema::{
    FieldError, FlattenEntity, FromValidatedRow, ParsedDriverTemplate, RowMappingContext,
    ValidatedRow, ValidationCode,
};
use std::{
    collections::{HashMap, HashSet},
    iter,
    sync::Arc,
};

use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/channel";

/// The original channel list, detail, and scoped observation permission.
pub(super) fn read_permission() -> Permission {
    Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Resource {
            resource: EntityType::Channel.to_string(),
            operation: Operation::Read.to_string(),
        },
        Permission::Scope("channel:read".into()),
    ])
}

/// Configure channel routes
///
/// # Description
/// Registers all channel management endpoints with the Actix web service
///
/// # Routes
/// - GET `/list`: Retrieve a list of all channels
/// - GET `/page`: Retrieve paginated list of channels
/// - GET `/detail/{id}`: Retrieve channel details by ID
/// - POST `/create`: Create a new channel
/// - PUT `/update`: Update channel information
/// - DELETE `/delete/{id}`: Delete channel
/// - POST `/change-status`: Change channel status
pub(crate) fn configure_routes(cfg: &mut ServiceConfig) {
    cfg.route("", web::post().to(create))
        .route("", web::put().to(update))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/change-status", web::put().to(change_status))
        .route("/{id}", web::delete().to(delete))
        .route("/{id}/sub-devices", web::get().to(get_sub_devices))
        .route("/{id}/activate", web::post().to(activate))
        .route("/{id}/log-level", web::get().to(get_channel_log_level))
        .route("/{id}/log-level", web::put().to(set_channel_log_level))
        .route("/{id}/log-level", web::delete().to(clear_channel_log_level))
        .route(
            "{id}/import-device-preview",
            web::post().to(import_device_preview),
        )
        .route(
            "{id}/import-device-commit",
            web::post().to(import_device_commit),
        )
        .route(
            "{id}/import-device-points-preview",
            web::post().to(import_device_points_preview),
        )
        .route(
            "{id}/import-device-points-commit",
            web::post().to(import_device_points_commit),
        );
}

/// Initialize RBAC rules for channel module
///
/// # Description
/// Sets up role-based access control rules for the channel management endpoints
///
/// # Parameters
/// - `router_prefix`: Base URL prefix for all routes
/// - `perm_checker`: Permission checker instance for registering rules
///
/// # Returns
/// - `NGResult<(), RBACError>`: Success or error result
#[inline]
#[instrument(name = "init-channel-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> NGResult<(), RBACError> {
    let rules = vec![
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/activate"),
            activation_rule()?,
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/list"),
            Box::new(has_permission(read_permission())),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/page"),
            Box::new(has_permission(read_permission())),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/detail/{{id}}"),
            Box::new(has_permission(read_permission())),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Create,
                )?)
                .or(has_scope("channel:create")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Write,
                )?)
                .or(has_scope("channel:write")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Delete,
                )?)
                .or(has_scope("channel:delete")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/change-status"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Write,
                )?)
                .or(has_scope("channel:write")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/import-device-preview"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Read,
                )?)
                .or(has_scope("channel:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/import-device-commit"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Write,
                )?)
                .or(has_scope("channel:write")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/import-device-points-preview"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Read,
                )?)
                .or(has_scope("channel:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/import-device-points-commit"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Write,
                )?)
                .or(has_scope("channel:write")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/sub-devices"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Read,
                )?)
                .or(has_scope("channel:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/log-level"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Read,
                )?)
                .or(has_scope("channel:read")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/log-level"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Write,
                )?)
                .or(has_scope("channel:write")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/log-level"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Write,
                )?)
                .or(has_scope("channel:write")?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Channel module RBAC rules initialized successfully");
    Ok(())
}

/// Retrieve a list of all channels
///
/// # Endpoint
/// `GET /api/channel/list`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel read permission on the Channel resource type
///
/// # Returns
/// A channel list or the original error response, with admitted persisted and runtime fields retained through output.
pub async fn list(
    state: web::Data<Arc<AppState>>,
    sort: ValidatedQuery<SortParams>,
    context: RequestContext,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<ChannelInfo>>>>> {
    let can_activate = activation_allowed(context, &state).await?;
    let input = sort.into_inner();
    let receiving = input.context();
    let result = input
        .then(|sort| async { ChannelRepository::list(sort, receiving.storage_credit()).await })
        .await;
    let snapshot = match result.transpose() {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(error.map(|error| Err(receiver::failure(error)))),
    };
    let parts = snapshot.into_parts();
    let manager = state.gateway.southward_manager();
    receiver::receive_list(
        parts.value,
        parts.retention.wrap(()),
        manager.as_ref(),
        can_activate,
    )
    .await
}

/// Retrieve paginated list of channels
///
/// # Endpoint
/// `GET /api/channel/page`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel read permission on the Channel resource type
///
/// # Returns
/// A page or the original error response, with admitted DTO storage retained through rendering.
pub async fn page(
    params: ValidatedQuery<ChannelPageParams>,
    state: web::Data<Arc<AppState>>,
    context: RequestContext,
) -> WebResult<RequestInput<WebResult<WebResponse<PageResult<ChannelInfo>>>>> {
    let can_activate = activation_allowed(context, &state).await?;
    let input = params.into_inner();
    let receiving = input.context();
    let result = input
        .then(|params| async { ChannelRepository::page(params, receiving.storage_credit()).await })
        .await;
    let snapshot = match result.transpose() {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(error.map(|error| Err(receiver::failure(error)))),
    };
    let parts = snapshot.into_parts();
    let manager = state.gateway.southward_manager();
    receiver::receive_page(
        parts.value,
        parts.retention.wrap(()),
        manager.as_ref(),
        can_activate,
    )
    .await
}

/// Retrieve channel details by ID
///
/// # Endpoint
/// `GET /api/channel/detail/{id}`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel read permission on the Channel resource type
///
/// # Returns
/// Channel details or the original error response, retaining admitted persisted and runtime fields through output.
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    context: RequestContext,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ChannelInfo>>>> {
    let can_activate = activation_allowed(context, &state).await?;
    let receiving = arrival.fixed(())?;
    let snapshot = ChannelRepository::detail(req.id, receiving.storage_credit())
        .await
        .map_err(receiver::failure)?
        .ok_or(WebError::NotFound(EntityType::Channel.to_string()))?;
    let manager = state.gateway.southward_manager();
    receiver::receive_detail(snapshot, receiving, manager.as_ref(), can_activate).await
}

/// Create a new channel
///
/// # Endpoint
/// `POST /api/channel/create`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel create permission on the Channel resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When channel data is invalid
/// - Internal Server Error (500): When channel creation fails
pub async fn create(
    channel: ValidatedJson<NewChannel>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = channel.into_inner();
    if let Err(error) = state
        .validator
        .validate_input(&input, Operation::Create, |value| {
            channel::ActiveModel::try_from(value)
                .map_err(|error| WebError::BadRequest(error.to_string()))
        })
        .await
    {
        return input.map(|_| Err(error));
    }
    let result = state.gateway.create_channel(input).await;
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Update channel information
///
/// # Endpoint
/// `PUT /api/channel/update`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel write permission on the Channel resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When channel data is invalid
/// - Internal Server Error (500): When channel update fails
pub async fn update(
    channel: ValidatedJson<UpdateChannel>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = channel.into_inner();
    if let Err(error) = state
        .validator
        .validate_input(&input, Operation::Write, |value| {
            channel::ActiveModel::try_from(value)
                .map_err(|error| WebError::BadRequest(error.to_string()))
        })
        .await
    {
        return input.map(|_| Err(error));
    }
    let result = state.gateway.update_channel(input).await;
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Delete channel
///
/// # Endpoint
/// `DELETE /api/channel/delete/{id}`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel delete permission on the Channel resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Not Found (404): When channel is not found
/// - Internal Server Error (500): When channel deletion fails
pub async fn delete(
    params: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = arrival.fixed(params.id)?;
    Ok(state.gateway.delete_channel(input).await.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    }))
}

/// Change channel status
///
/// # Endpoint
/// `POST /api/channel/change-status`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel write permission on the Channel resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When channel data is invalid
/// - Internal Server Error (500): When channel status change fails
pub async fn change_status(
    req: ValidatedJson<ChangeChannelStatus>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = req.into_inner();
    match ChannelRepository::find_by_id(input.id).await {
        Ok(Some(_)) => {}
        Ok(None) => return input.map(|_| Err(WebError::NotFound(EntityType::Channel.to_string()))),
        Err(error) => return input.map(|_| Err(error.into())),
    }
    state
        .gateway
        .change_channel_status(input)
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Get sub devices by channel id
///
/// # Endpoint
/// `GET /api/channel/{id}/sub-devices`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel read permission on the Channel resource type
///
/// # Returns
/// - `WebResult<WebResponse<Vec<DeviceInfo>>>`: List of sub devices on success
///   or appropriate error response
pub async fn get_sub_devices(
    params: ValidatedPath<PathId>,
    sort: ValidatedQuery<SortParams>,
) -> RequestInput<WebResult<WebResponse<Vec<DeviceInfo>>>> {
    let input = sort.into_inner();
    let receiving = input.context();
    let result = input
        .then(|sort| async {
            DeviceRepository::by_channel(params.id, sort, receiving.storage_credit()).await
        })
        .await;
    match result.transpose() {
        Ok(snapshot) => {
            let parts = snapshot.into_parts();
            device_receiver::receive_by_channel(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(device_receiver::failure(error))),
    }
}

#[inline]
async fn build_channel_log_level_view(id: i32) -> Result<ChannelLogLevelView, WebError> {
    // Validate channel exists.
    ChannelRepository::find_by_id(id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Channel.to_string()))?;

    let rt = log_control::global().ok_or(WebError::InternalError(
        "Log control runtime is not initialized".to_string(),
    ))?;
    let overrides = rt.overrides();
    let effective = overrides.effective_channel_level(id);
    let lease = overrides.active_scope_lease(LogOverrideScope::Channel(id));
    let s = rt.settings();

    Ok(ChannelLogLevelView {
        channel_id: id,
        effective,
        r#override: lease.map(|l| ChannelLogOverrideView {
            level: l.level,
            ttl_ms: l.ttl_ms,
            expires_at_ms: l.expires_at_ms,
        }),
        ttl: TtlRange {
            min_ms: s.override_min_ttl_ms,
            max_ms: s.override_max_ttl_ms,
            default_ms: s.override_default_ttl_ms,
        },
    })
}

#[instrument(name = "get-channel-log-level", skip_all)]
pub async fn get_channel_log_level(
    params: ValidatedPath<PathId>,
) -> WebResult<WebResponse<ChannelLogLevelView>> {
    let id = params.id;
    Ok(WebResponse::ok(build_channel_log_level_view(id).await?))
}

#[instrument(name = "set-channel-log-level", skip_all)]
pub async fn set_channel_log_level(
    params: ValidatedPath<PathId>,
    req: RequestJson<SetChannelLogLevelRequest>,
) -> WebResult<WebResponse<ChannelLogLevelView>> {
    let id = params.id;
    let req = req.into_inner();

    // Validate channel exists (avoid leaking overrides for invalid ids).
    ChannelRepository::find_by_id(id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Channel.to_string()))?;

    let rt = log_control::global().ok_or(WebError::InternalError(
        "Log control runtime is not initialized".to_string(),
    ))?;
    let s = rt.settings();
    let ttl = req.ttl_ms.unwrap_or(s.override_default_ttl_ms);
    s.validate_override_ttl_ms(ttl)
        .map_err(|e| WebError::BadRequest(e.to_string()))?;

    rt.overrides()
        .set_temporary_override(LogOverrideScope::Channel(id), req.level, ttl);

    Ok(WebResponse::ok(build_channel_log_level_view(id).await?))
}

#[instrument(name = "clear-channel-log-level", skip_all)]
pub async fn clear_channel_log_level(
    params: ValidatedPath<PathId>,
) -> WebResult<WebResponse<ChannelLogLevelView>> {
    let id = params.id;

    ChannelRepository::find_by_id(id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Channel.to_string()))?;

    let rt = log_control::global().ok_or(WebError::InternalError(
        "Log control runtime is not initialized".to_string(),
    ))?;
    rt.overrides().clear_scope(LogOverrideScope::Channel(id));

    Ok(WebResponse::ok(build_channel_log_level_view(id).await?))
}

/// Import device template
///
/// # Endpoint
/// `GET /api/channel/{id}/import-device`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel read permission on the Channel resource type
///
/// # Returns
/// - `WebResult<WebResponse<ImportPreview>>`: Preview of imported devices on success
///   or appropriate error response
pub async fn import_device_preview(
    params: ValidatedPath<PathId>,
    mut multipart: Multipart,
    database: Option<web::Data<sea_orm::DatabaseConnection>>,
    imports: web::Data<crate::api::boot::import::transport::Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ImportPreview>>>> {
    let database = super::import::read_database(database).await?;
    let driver = DriverRepository::for_channel(&database, params.id)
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
            FlattenEntity::Device,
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

                Ok(ImportPreview {
                    total_rows: total,
                    valid: valids.len(),
                    invalid: total.saturating_sub(valids.len()),
                    warn: warn_count,
                    errors: errors.into_iter().take(50).collect(),
                })
            },
        )
        .await;
    Ok(prepared.map(|result| result.map(WebResponse::ok)))
}

/// Import device template and commit
///
/// # Endpoint
/// `POST /api/channel/{id}/import-device`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel read permission on the Channel resource type
///
/// # Returns
/// - `WebResult<WebResponse<CommitResult>>`: Result of import and commit on success
///   or appropriate error response
pub async fn import_device_commit(
    params: ValidatedPath<PathId>,
    mut multipart: Multipart,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
    imports: web::Data<crate::api::boot::import::transport::Service>,
) -> WebResult<RequestInput<WebResult<WebResponse<CommitResult>>>> {
    let channel = match ChannelRepository::find_by_id(params.id).await? {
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
    let channel_id = channel.id;
    let driver_type = driver.driver_type;
    let source_type = driver_type.clone();
    let prepared = imports
        .prepare(
            &arrival,
            uploaded,
            driver.metadata,
            source_type,
            FlattenEntity::Device,
            move |parsed, limits, check| -> WebResult<PreparedDeviceCommit> {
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

                let devices: Vec<NewDevice> = template
                    .map_to_domain(
                        valids,
                        RowMappingContext {
                            entity_id: channel_id,
                            driver_type: driver_type.clone(),
                            locale,
                        },
                    )
                    .map_err(|e| WebError::UnprocessableEntity(e.to_string()))?;

                Ok(PreparedDeviceCommit {
                    total_rows,
                    warn_count,
                    valid_count,
                    devices,
                    errors,
                })
            },
        )
        .await;
    let prepared = match prepared.transpose() {
        Ok(prepared) => prepared,
        Err(error) => return Ok(error.map(Err)),
    };

    // Commit via gateway
    let parts = prepared.into_parts();
    let prepared = parts.value;
    let num_devices = prepared.devices.len();
    let input = parts.retention.wrap(prepared.devices);
    let result = state.gateway.create_devices(input).await;
    Ok(result.map(|result| {
        result
            .map(|()| {
                WebResponse::ok(CommitResult {
                    total_rows: prepared.total_rows,
                    valid: prepared.valid_count,
                    invalid: prepared.total_rows.saturating_sub(prepared.valid_count),
                    warn: prepared.warn_count,
                    inserted: num_devices,
                    errors: prepared.errors,
                })
            })
            .map_err(WebError::from)
    }))
}

/// Group validated rows by device name and validate consistency within each group.
///
/// Returns a map from device_name to rows, and a vector of validation errors
/// if any device group has inconsistent device_type or device_driver_config fields.
fn group_rows_by_device(
    rows: Vec<ValidatedRow>,
) -> Result<HashMap<String, Vec<ValidatedRow>>, Vec<FieldError>> {
    let mut groups: HashMap<String, DeviceGroup> = HashMap::new();
    let mut errors: Vec<FieldError> = Vec::new();

    for row in rows {
        let device_name = row
            .values
            .get("device_name")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        if device_name.is_empty() {
            errors.push(FieldError {
                row: row.row_index,
                field: "device_name".to_string(),
                code: ValidationCode::Required,
                message: "device_name is required".to_string(),
            });
            continue;
        }

        let current_device_type = row.values.get("device_type").and_then(|v| v.as_str());
        let current_device_config = row.values.get("device_driver_config");

        if let Some(group) = groups.get_mut(device_name) {
            // Validate device_type consistency
            let ref_device_type = group.ref_device_type.as_deref();
            if current_device_type != ref_device_type {
                errors.push(FieldError {
                    row: row.row_index,
                    field: "device_type".to_string(),
                    code: ValidationCode::TypeMismatch,
                    message: format!(
                        "device_type mismatch: expected {:?}, got {:?} for device {}",
                        ref_device_type, current_device_type, device_name
                    ),
                });
            }

            // Validate device_driver_config consistency (treat missing as empty object)
            let config_mismatch = match current_device_config {
                Some(v) => v != &group.ref_device_config,
                None => !matches!(
                    group.ref_device_config,
                    serde_json::Value::Object(ref m) if m.is_empty()
                ),
            };
            if config_mismatch {
                errors.push(FieldError {
                    row: row.row_index,
                    field: "device_driver_config".to_string(),
                    code: ValidationCode::TypeMismatch,
                    message: format!("device_driver_config mismatch for device {}", device_name),
                });
            }

            group.rows.push(row);
        } else {
            // First time seeing this device: snapshot reference values.
            let ref_device_type = current_device_type.map(|s| s.to_string());
            let ref_device_config = current_device_config
                .cloned()
                .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
            groups.insert(
                device_name.to_string(),
                DeviceGroup {
                    ref_device_type,
                    ref_device_config,
                    rows: vec![row],
                },
            );
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(groups
        .into_iter()
        .map(|(k, g)| (k, g.rows))
        .collect::<HashMap<_, _>>())
}

/// Validate device-level consistency constraints for `FlattenEntity::DevicePoints`.
///
/// # Why this exists
/// `DevicePoints` import represents a logical "device" repeated across multiple rows (one per point).
/// We must ensure that some device-level fields are consistent within the same `device_name`.
///
/// # What it validates
/// - `device_name` is required
/// - For the same `device_name`, all rows must have the same `device_type`
/// - For the same `device_name`, all rows must have the same `device_driver_config`
///
/// # Performance
/// This runs in a single pass over `rows` and does **not** clone the input rows.
fn validate_device_group_consistency(rows: &[ValidatedRow]) -> Vec<FieldError> {
    let mut refs: HashMap<String, DeviceRef> = HashMap::new();
    let mut errors: Vec<FieldError> = Vec::new();

    for row in rows {
        let device_name = row
            .values
            .get("device_name")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        if device_name.is_empty() {
            errors.push(FieldError {
                row: row.row_index,
                field: "device_name".to_string(),
                code: ValidationCode::Required,
                message: "device_name is required".to_string(),
            });
            continue;
        }

        let current_device_type = row.values.get("device_type").and_then(|v| v.as_str());
        let current_device_config = row.values.get("device_driver_config");

        if let Some(existing) = refs.get(device_name) {
            // device_type consistency
            let ref_device_type = existing.device_type.as_deref();
            if current_device_type != ref_device_type {
                errors.push(FieldError {
                    row: row.row_index,
                    field: "device_type".to_string(),
                    code: ValidationCode::TypeMismatch,
                    message: format!(
                        "device_type mismatch: expected {:?}, got {:?} for device {}",
                        ref_device_type, current_device_type, device_name
                    ),
                });
            }

            // device_driver_config consistency (treat missing as empty object)
            let config_mismatch = match current_device_config {
                Some(v) => v != &existing.device_driver_config,
                None => !matches!(
                    existing.device_driver_config,
                    serde_json::Value::Object(ref m) if m.is_empty()
                ),
            };
            if config_mismatch {
                errors.push(FieldError {
                    row: row.row_index,
                    field: "device_driver_config".to_string(),
                    code: ValidationCode::TypeMismatch,
                    message: format!("device_driver_config mismatch for device {}", device_name),
                });
            }
        } else {
            // First time seeing this device_name: snapshot reference values once per device.
            let ref_device_type = current_device_type.map(|s| s.to_string());
            let ref_device_config = current_device_config
                .cloned()
                .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
            refs.insert(
                device_name.to_string(),
                DeviceRef {
                    device_type: ref_device_type,
                    device_driver_config: ref_device_config,
                },
            );
        }
    }

    errors
}

/// Import device with points template preview
///
/// # Endpoint
/// `POST /api/channel/{id}/import-device-points-preview`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel read permission on the Channel resource type
///
/// # Returns
/// - `WebResult<WebResponse<ImportPreview>>`: Preview of imported devices and points on success
///   or appropriate error response
pub async fn import_device_points_preview(
    params: ValidatedPath<PathId>,
    mut multipart: Multipart,
    database: Option<web::Data<sea_orm::DatabaseConnection>>,
    imports: web::Data<crate::api::boot::import::transport::Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ImportPreview>>>> {
    let database = super::import::read_database(database).await?;
    let driver = DriverRepository::for_channel(&database, params.id)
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
            FlattenEntity::DevicePoints,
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

                // Validate device-level consistency without cloning all rows
                let group_errors = validate_device_group_consistency(&valids);
                let field_invalid = total.saturating_sub(valids.len());
                let group_invalid = group_errors
                    .iter()
                    .map(|error| error.row)
                    .collect::<HashSet<_>>()
                    .len();

                // Combine validation errors and compute row-level statistics.
                // Note:
                // - `validate_and_normalize_rows` already filters out rows with field-level errors from `valids`.
                // - `validate_device_group_consistency` may introduce additional errors for otherwise field-valid rows.
                // - A single row can have multiple `FieldError`s; we must deduplicate by row index to avoid
                //   double-counting the same row as multiple invalid entries.
                let mut all_errors = errors;
                all_errors.extend(group_errors);

                let invalid = field_invalid + group_invalid;
                let valid = total.saturating_sub(invalid);

                Ok(ImportPreview {
                    total_rows: total,
                    valid,
                    invalid,
                    warn: warn_count,
                    errors: all_errors.into_iter().take(50).collect(),
                })
            },
        )
        .await;
    Ok(prepared.map(|result| result.map(WebResponse::ok)))
}

/// Import device with points template and commit
///
/// # Endpoint
/// `POST /api/channel/{id}/import-device-points-commit`
///
/// # Authorization
/// Requires `system_admin` role
/// Channel write permission on the Channel resource type
///
/// # Returns
/// - `WebResult<WebResponse<CommitResult>>`: Result of import and commit on success
///   or appropriate error response
pub async fn import_device_points_commit(
    params: ValidatedPath<PathId>,
    mut multipart: Multipart,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
    imports: web::Data<crate::api::boot::import::transport::Service>,
) -> WebResult<RequestInput<WebResult<WebResponse<CommitResult>>>> {
    let channel = match ChannelRepository::find_by_id(params.id).await? {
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
    let channel_id = channel.id;
    let driver_type = driver.driver_type;
    let source_type = driver_type.clone();
    let prepared = imports
        .prepare(
            &arrival,
            uploaded,
            driver.metadata,
            source_type,
            FlattenEntity::DevicePoints,
            move |parsed, limits, check| -> WebResult<PreparedDevicePointsCommit> {
                let ParsedDriverTemplate {
                    metadata,
                    template,
                    rows,
                } = parsed;

                let locale = metadata.locale.clone();

                // Validate and normalize
                let total_rows = rows.len();
                let (valids, errors, warn_count) =
                    super::import::validate_for_commit(&template, rows, &locale, limits, check)?;

                // Group by device and validate device-level consistency in a single pass
                let grouped = group_rows_by_device(valids).map_err(|group_errors| {
                    WebError::UnprocessableEntity(format!(
                        "Device grouping errors: {}",
                        group_errors
                            .iter()
                            .map(|e| format!("row {}: {}", e.row, e.message))
                            .collect::<Vec<_>>()
                            .join("; ")
                    ))
                })?;

                let mut devices: Vec<NewDevice> = Vec::new();
                let mut device_name_to_type: HashMap<String, String> = HashMap::new();
                let mut points_by_device: HashMap<String, Vec<(usize, NewPoint)>> = HashMap::new();

                for (device_name, group_rows) in grouped.into_iter() {
                    if group_rows.is_empty() {
                        continue;
                    }

                    // The first row contains device fields; points are in every row.
                    let mut row_iter = group_rows.into_iter();
                    let first_row = match row_iter.next() {
                        Some(r) => r,
                        None => continue,
                    };

                    let device_context = RowMappingContext {
                        entity_id: channel_id,
                        driver_type: driver_type.clone(),
                        locale: locale.clone(),
                    };

                    // Map device fields: move `device_driver_config` to `driver_config` for NewDevice mapping.
                    // Note: cloning once per **device** is acceptable and avoids cloning per **point row**.
                    let mut device_row_values = first_row.values.clone();
                    if let Some(device_config) = device_row_values.remove("device_driver_config") {
                        device_row_values.insert("driver_config".to_string(), device_config);
                    }
                    let device_row = ValidatedRow {
                        row_index: first_row.row_index,
                        values: device_row_values,
                    };

                    let new_device = NewDevice::from_validated_row(&device_row, &device_context)
                        .map_err(|error| WebError::UnprocessableEntity(error.to_string()))?;

                    device_name_to_type.insert(device_name.clone(), new_device.device_type.clone());
                    devices.push(new_device);

                    // Build point rows without cloning: consume owned `ValidatedRow` values and remove keys in-place.
                    let mut point_rows: Vec<(usize, NewPoint)> = Vec::new();

                    for row in iter::once(first_row).chain(row_iter) {
                        let mut point_row_values = row.values;
                        point_row_values.remove("device_name");
                        point_row_values.remove("device_type");
                        point_row_values.remove("device_driver_config");

                        // Ensure driver_config exists (for point-level driver config)
                        if !point_row_values.contains_key("driver_config") {
                            point_row_values.insert(
                                "driver_config".to_string(),
                                serde_json::Value::Object(serde_json::Map::new()),
                            );
                        }

                        let point_row = ValidatedRow {
                            row_index: row.row_index,
                            values: point_row_values,
                        };
                        // Convert once before publication. Only the generated device ID is
                        // attached after persistence; no row conversion can fail at that stage.
                        let mut point = NewPoint::from_validated_row(&point_row, &device_context)
                            .map_err(|error| {
                            WebError::UnprocessableEntity(error.to_string())
                        })?;
                        point.device_id = 0;
                        point_rows.push((point_row.row_index, point));
                    }

                    points_by_device.insert(device_name, point_rows);
                }

                Ok(PreparedDevicePointsCommit {
                    total_rows,
                    warn_count,
                    devices,
                    device_name_to_type,
                    points_by_device,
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
    let admitted = parts.retention.wrap(());
    let PreparedDevicePointsCommit {
        total_rows,
        warn_count,
        devices,
        device_name_to_type,
        points_by_device,
        errors,
    } = parts.value;

    // Create devices first
    let num_devices = devices.len();
    let input = admitted.context().map(|()| devices);
    let context = match state.gateway.create_devices(input).await.transpose() {
        Ok(context) => context,
        Err(error) => return Ok(error.map(|error| Err(error.into()))),
    };

    // Devices are already committed. Read and decode the complete original channel
    // set under that accepted input's receipt before any point-name matching.
    let snapshot = match DeviceRepository::by_channel(
        channel.id,
        SortParams::default(),
        context.storage_credit(),
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(context.map(|()| Err(device_receiver::failure(error)))),
    };
    let created_devices =
        match device_receiver::receive_records(snapshot, context.context()).transpose() {
            Ok(devices) => devices,
            Err(error) => return Ok(error.map(Err)),
        };

    // Move the whole admitted DeviceInfo value into the real blocking work.
    // Prepared maps and newly produced points/errors remain separate receiving gaps.
    let mut all_errors = errors;
    let mapped = arrival
        .blocking(context.context(), created_devices, move |created_devices| {
            let mut retained_devices = created_devices.into_parts();
            let mut points: Vec<NewPoint> = Vec::new();
            let mut errors: Vec<FieldError> = Vec::new();

            {
                let matching = device_receiver::MatchingDevices::new(&mut retained_devices.value);
                for (device_name, point_rows) in points_by_device.into_iter() {
                    let device_id = device_name_to_type
                        .get(&device_name)
                        .and_then(|expected_type| matching.find_id(&device_name, expected_type));
                    let Some(device_id) = device_id else {
                        if let Some(first) = point_rows.first() {
                            errors.push(FieldError {
                                row: first.0,
                                field: "device".to_string(),
                                code: ValidationCode::Unknown,
                                message: format!(
                                    "Device not found after creation: {}",
                                    device_name
                                ),
                            });
                        }
                        continue;
                    };
                    for (_, mut point) in point_rows {
                        point.device_id = device_id;
                        points.push(point);
                    }
                }
            }
            // InputParts retires actual DeviceInfo storage before its receiving receipt.
            drop(retained_devices);
            Ok((points, errors))
        })
        .await;
    let (points_to_create, point_errors) = match mapped {
        Ok(mapped) => mapped,
        // New host-capacity/cancellation failure is a post-device-commit failure.
        // It must not recreate devices or pretend their earlier commit rolled back.
        Err(error) => return Ok(context.map(|()| Err(error))),
    };

    all_errors.extend(point_errors);
    let num_points = points_to_create.len();

    let invalid_row_count = all_errors
        .iter()
        .map(|e| e.row)
        .collect::<HashSet<_>>()
        .len();

    // Create points
    let input = match context.derive(|| {
        let mut scope = crate::ingress::decode::Scope::new(context.origin().allocation_budget());
        let points = crate::ingress::decode::Decode::copy_value(&points_to_create, &mut scope)
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
        Ok((points, scope.into_credit()))
    }) {
        Ok(input) => input,
        Err(_) => return Ok(context.map(|()| Err(WebError::TooManyRequests))),
    };
    drop(points_to_create);
    let result = state.gateway.create_points(input).await;
    Ok(result.map(|result| {
        result
            .map(|()| {
                WebResponse::ok(CommitResult {
                    total_rows,
                    valid: total_rows.saturating_sub(invalid_row_count),
                    invalid: invalid_row_count,
                    warn: warn_count,
                    inserted: num_devices + num_points,
                    errors: all_errors.into_iter().take(50).collect(),
                })
            })
            .map_err(WebError::from)
    }))
}

/// Retry a failed/pending configuration without incrementing its desired revision.
pub async fn activate(
    params: ValidatedPath<PathId>,
    body: ValidatedJson<ActivateRequest>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<
    RequestInput<
        WebResult<WebResponse<ng_gateway_models::domain::configuration::ConfigurationView>>,
    >,
> {
    let body = body.into_inner();
    let revision = u64::from(body.expected_revision);
    let receiving = body.map(|_| ());
    state.gateway.activate_channel(params.id, revision).await?;
    let snapshot = ChannelRepository::detail(params.id, receiving.storage_credit())
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::NotFound(EntityType::Channel.to_string()))?;
    let channel = receiver::receive_metadata(snapshot, receiving).await?;
    Ok(channel.map(|channel| {
        channel.configuration.map(WebResponse::ok).ok_or_else(|| {
            WebError::InternalError("configuration activation evidence is missing".into())
        })
    }))
}

/// Share the exact policy between route enforcement and operator-facing capabilities.
fn activation_rule() -> Result<Box<dyn PermRule>, RBACError> {
    Ok(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
        .or(has_resource_operation(
            EntityType::Channel,
            Operation::Write,
        )?)
        .or(has_scope("channel:write")?))
}

async fn activation_allowed(context: RequestContext, state: &AppState) -> WebResult<bool> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    activation_rule()
        .map_err(|error| WebError::InternalError(error.to_string()))?
        .check(
            "POST",
            "/channel/{id}/activate",
            ng_gateway_models::rbac::AuthorizationContext {
                principal: Arc::new(principal),
                authority: state.gateway.authentication(),
            },
        )
        .await
        .map_err(|error| WebError::InternalError(error.to_string()))
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/channel/channel_page.rs"]
mod receiving_tests;
