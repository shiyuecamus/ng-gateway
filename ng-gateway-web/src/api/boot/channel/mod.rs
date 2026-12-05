use serde_json::{Map, Value};
use web::Data;
pub(super) mod receiver;

use super::{device::receiver as device_receiver, topology};

use crate::{
    api::boot::{
        channel::receiver::{ReadFailure, StoredChannels},
        import::{
            self,
            transport::{self, Service},
        },
    },
    extractors::{
        query::{page_sort, page_window},
        ValidatedJson, ValidatedPath, ValidatedQuery,
    },
    ingress::{RequestArrival, RequestJson},
    middleware::RequestContext,
    rbac::{has_any_role, has_permission, has_resource_operation, has_scope},
    response::{error::WebError, handler, WebResponse, WebResult},
    DriverTemplateReads, ManagementServices, ScopedLogService,
};
use actix_multipart::Multipart;
use actix_web::{
    http::Method,
    web::{self, ServiceConfig},
};
use ng_gateway_contracts::management::{
    channel::{
        ChannelConnectionPolicyRequest, ChannelCreateRequest, ChannelCreateView,
        ChannelDetailRequest, ChannelDetailView, ChannelListRequest, ChannelListView,
        ChannelPageRequest, ChannelPageView, ChannelUpdateRequest, ChannelUpdateView,
    },
    connection::DecimalU64,
    device::{DeviceListRequest, DeviceListView},
};
use ng_gateway_domain::{
    authentication::{ChannelCreationGrant, Permission},
    domain::{
        channel::{
            encoded_connection_policy, ChangeChannelStatus, ChannelCreation, ChannelPageQuery,
            NewChannel, UpdateChannel,
        },
        common::PathId,
        configuration::{ActivateRequest, ConfigurationView},
        device::NewDevice,
        import::{
            CommitResult, DeviceGroup, DeviceRef, ImportPreview, ImportedDevicePoints,
            PreparedDeviceCommit, PreparedDevicePointsCommit,
        },
        point::NewPoint,
        system_settings::{ChannelLogLevelView, ChannelLogOverrideView, SetChannelLogLevelRequest},
    },
    enums::common::{CollectionType, EntityType, Operation, ReportType, Status as ChannelStatus},
    error::{rbac::RBACError, NGError, NGResult},
    ports::{channel_read::ChannelRead, logging::LogOverrideScope, topology::DeviceRead},
    rbac::{AuthorizationContext, PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_models::change::Patch;
use ng_gateway_sdk::{
    retry::RetryPolicy,
    southward::model::ConnectionPolicy,
    ui_schema::{
        FieldError, FlattenEntity, FromValidatedRow, ParsedDriverTemplate, RowMappingContext,
        ValidatedRow, ValidationCode,
    },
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
    cfg.route("", web::post().to(handler::RetainedHandler(create)))
        .route("", web::put().to(handler::RetainedHandler(update)))
        .route("/list", web::get().to(handler::RetainedHandler(list)))
        .route("/page", web::get().to(handler::RetainedHandler(page)))
        .route(
            "/detail/{id}",
            web::get().to(handler::RetainedHandler(get_by_id)),
        )
        .route(
            "/change-status",
            web::put().to(handler::RetainedHandler(change_status)),
        )
        .route("/{id}", web::delete().to(handler::RetainedHandler(delete)))
        .route(
            "/{id}/sub-devices",
            web::get().to(handler::RetainedHandler(get_sub_devices)),
        )
        .route(
            "/{id}/activate",
            web::post().to(handler::RetainedHandler(activate)),
        )
        .route("/{id}/log-level", web::get().to(get_channel_log_level))
        .route("/{id}/log-level", web::put().to(set_channel_log_level))
        .route("/{id}/log-level", web::delete().to(clear_channel_log_level))
        .route(
            "{id}/import-device-preview",
            web::post().to(handler::RetainedHandler(import_device_preview)),
        )
        .route(
            "{id}/import-device-commit",
            web::post().to(handler::RetainedHandler(import_device_commit)),
        )
        .route(
            "{id}/import-device-points-preview",
            web::post().to(handler::RetainedHandler(import_device_points_preview)),
        )
        .route(
            "{id}/import-device-points-commit",
            web::post().to(handler::RetainedHandler(import_device_points_commit)),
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
#[instrument(name = "init-channel-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
    state: Data<ManagementServices>,
    sort: ValidatedQuery<ChannelListRequest>,
    context: RequestContext,
) -> WebResult<RequestInput<WebResult<WebResponse<ChannelListView>>>> {
    let can_activate = activation_allowed(context, &state).await?;
    let input = sort
        .into_inner()
        .map(|request| ChannelRead::List(page_sort(request.sort_by, request.sort_order)));
    let snapshot = match load_collection(&state, input).await? {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(error.map(Err)),
    };
    let manager = &state.southward;
    receiver::receive_list(snapshot, manager.as_ref(), can_activate)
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
    params: ValidatedQuery<ChannelPageRequest>,
    state: Data<ManagementServices>,
    context: RequestContext,
) -> WebResult<RequestInput<WebResult<WebResponse<ChannelPageView>>>> {
    let can_activate = activation_allowed(context, &state).await?;
    let parts = params.into_inner().into_parts();
    let window = match page_window(parts.value.window(), parts.retention.storage_credit()) {
        Ok(window) => window,
        Err(error) => return Ok(parts.retention.wrap(Err(error))),
    };
    let query = ChannelPageQuery {
        window,
        name: parts.value.name,
        status: parts.value.status,
        sort: page_sort(parts.value.sort_by, parts.value.sort_order),
    };
    let input = parts.retention.wrap(ChannelRead::Page(query));
    let snapshot = match load_collection(&state, input).await? {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(error.map(Err)),
    };
    let manager = &state.southward;
    receiver::receive_page(snapshot, manager.as_ref(), can_activate)
}

async fn load_collection(
    state: &ManagementServices,
    input: RequestInput<ChannelRead>,
) -> WebResult<Result<StoredChannels, RequestInput<WebError>>> {
    let parts = input.into_parts();
    let reader = match state.topology.reader() {
        Ok(reader) => reader,
        Err(error) => return Ok(Err(parts.retention.wrap(error.into()))),
    };
    match receiver::load(reader, parts.value, &parts.retention).await {
        Ok(snapshot) => Ok(Ok(snapshot)),
        Err(ReadFailure::Selection(error)) => {
            Ok(Err(parts.retention.wrap(topology::failure(error))))
        }
        Err(error) => Err(error.into()),
    }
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
    req: ValidatedPath<ChannelDetailRequest>,
    state: Data<ManagementServices>,
    context: RequestContext,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ChannelDetailView>>>> {
    let can_activate = activation_allowed(context, &state).await?;
    let receiving = arrival.fixed(())?.into_parts().retention;
    let reader = state.topology.reader()?;
    let snapshot = receiver::load(reader, ChannelRead::Detail(req.id), &receiving).await?;
    let manager = &state.southward;
    receiver::receive_detail(snapshot, manager.as_ref(), can_activate)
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
    context: RequestContext,
    channel: ValidatedJson<ChannelCreateRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<ChannelCreateView>>> {
    let input = channel.into_inner();
    let Some(principal) = context.principal else {
        return input.map(|_| Err(WebError::Unauthorized));
    };
    let status = match input.status {
        0 => ChannelStatus::Enabled,
        1 => ChannelStatus::Disabled,
        _ => {
            return input.map(|_| {
                Err(WebError::BadRequest(
                    "invalid initial channel status".into(),
                ))
            })
        }
    };
    let creation = Permission::operation(EntityType::Channel, Operation::Create, "channel:create");
    let required = if status == ChannelStatus::Enabled {
        Permission::All(vec![creation, activation_permission()])
    } else {
        creation
    };
    let decision = state
        .authentication
        .authorize(
            principal.user_id,
            principal.credential_generation,
            &required,
        )
        .await
        .and_then(|decision| ChannelCreationGrant::granted(&principal, decision));
    let authority = match decision {
        Ok(authority) => authority,
        Err(error) => return input.map(|_| Err(WebError::from(error))),
    };
    let connection_policy = connection_settings(input.connection_policy);
    if let Err(error) = encoded_connection_policy(&connection_policy) {
        return input.map(|_| Err(WebError::BadRequest(error.to_string())));
    }
    let command = input.map(|request| ChannelCreation {
        authority,
        channel: NewChannel {
            status,
            name: request.name,
            driver_id: request.driver_id,
            collection_type: if request.collection_type == 0 {
                CollectionType::Report
            } else {
                CollectionType::Collection
            },
            period: request.period,
            report_type: if request.report_type == 0 {
                ReportType::Change
            } else {
                ReportType::Always
            },
            connection_policy,
            driver_config: request.driver_config,
        },
    });
    state
        .channel_commands
        .create_channel(command)
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(ChannelCreateView(true)))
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
    channel: ValidatedJson<ChannelUpdateRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<ChannelUpdateView>>> {
    let input = channel.into_inner();
    let connection_policy = connection_settings(input.connection_policy);
    if let Err(error) = connection_policy.validate() {
        return input.map(|_| Err(WebError::BadRequest(error.to_string())));
    }
    let command = input.map(|request| UpdateChannel {
        id: request.id,
        name: request.name,
        driver_id: request.driver_id,
        collection_type: if request.collection_type == 0 {
            CollectionType::Report
        } else {
            CollectionType::Collection
        },
        period: request.period.0,
        report_type: if request.report_type == 0 {
            ReportType::Change
        } else {
            ReportType::Always
        },
        connection_policy,
        driver_config: request.driver_config,
    });
    let result = state.channel_commands.update_channel(command).await;
    result.map(|result| {
        result
            .map(|()| WebResponse::ok(ChannelUpdateView(true)))
            .map_err(WebError::from)
    })
}

pub(super) fn connection_settings(request: ChannelConnectionPolicyRequest) -> ConnectionPolicy {
    fn assigned<T>(change: Patch<T>, default: T) -> T {
        match change {
            Patch::Keep => default,
            Patch::Set(value) => value,
        }
    }
    let defaults = ConnectionPolicy::default();
    let retry = request.backoff;
    ConnectionPolicy {
        connect_timeout_ms: assigned(
            request.connect_timeout_ms,
            DecimalU64(defaults.connect_timeout_ms),
        )
        .0,
        read_timeout_ms: assigned(
            request.read_timeout_ms,
            DecimalU64(defaults.read_timeout_ms),
        )
        .0,
        write_timeout_ms: assigned(
            request.write_timeout_ms,
            DecimalU64(defaults.write_timeout_ms),
        )
        .0,
        backoff: RetryPolicy {
            max_attempts: retry.max_attempts,
            initial_interval_ms: assigned(
                retry.initial_interval_ms,
                DecimalU64(defaults.backoff.initial_interval_ms),
            )
            .0,
            max_interval_ms: assigned(
                retry.max_interval_ms,
                DecimalU64(defaults.backoff.max_interval_ms),
            )
            .0,
            randomization_factor: assigned(
                retry.randomization_factor,
                defaults.backoff.randomization_factor,
            ),
            multiplier: assigned(retry.multiplier, defaults.backoff.multiplier),
            max_elapsed_time_ms: retry.max_elapsed_time_ms.map(|value| value.0),
        },
    }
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
    state: Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = arrival.fixed(params.id)?;
    Ok(state
        .channel_commands
        .delete_channel(input)
        .await
        .map(|result| {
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
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = req.into_inner();
    let reader = match state.topology.reader() {
        Ok(reader) => reader,
        Err(error) => return input.map(|_| Err(error.into())),
    };
    match reader.channel_exists(input.id).await {
        Ok(true) => {}
        Ok(false) => {
            return input.map(|_| Err(WebError::NotFound(EntityType::Channel.to_string())))
        }
        Err(error) => return input.map(|_| Err(error.into())),
    }
    state
        .channel_commands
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
/// - `WebResult<WebResponse<DeviceListView>>`: List of sub devices on success
///   or appropriate error response
pub async fn get_sub_devices(
    params: ValidatedPath<PathId>,
    sort: ValidatedQuery<DeviceListRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<DeviceListView>>> {
    let input = sort
        .into_inner()
        .map(|sort| DeviceRead::ByChannel(params.id, page_sort(sort.sort_by, sort.sort_order)));
    state
        .topology
        .devices(input, device_receiver::receive_by_channel)
        .await
}

async fn channel_log_level_view(
    id: i32,
    logging: &ScopedLogService,
) -> Result<ChannelLogLevelView, WebError> {
    let target = LogOverrideScope::Channel(id);
    logging.require_target(target).await?;
    let scope = logging.control.scope_state(target);
    Ok(ChannelLogLevelView {
        channel_id: id,
        effective: scope.effective,
        r#override: scope.active_override.map(|lease| ChannelLogOverrideView {
            level: lease.level,
            ttl_ms: lease.ttl_ms,
            expires_at_ms: lease.expires_at_ms,
        }),
        ttl: scope.ttl,
    })
}

#[instrument(name = "get-channel-log-level", skip_all)]
pub async fn get_channel_log_level(
    params: ValidatedPath<PathId>,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<ChannelLogLevelView>> {
    let id = params.id;
    Ok(WebResponse::ok(
        channel_log_level_view(id, &state.scoped_logging).await?,
    ))
}

#[instrument(name = "set-channel-log-level", skip_all)]
pub async fn set_channel_log_level(
    params: ValidatedPath<PathId>,
    req: RequestJson<SetChannelLogLevelRequest>,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<ChannelLogLevelView>> {
    let id = params.id;
    let req = req.into_inner();

    let logging = &state.scoped_logging;
    let target = LogOverrideScope::Channel(id);
    logging.require_target(target).await?;
    logging
        .control
        .set_override(target, req.level, req.ttl_ms)
        .map_err(|e| WebError::BadRequest(e.to_string()))?;

    Ok(WebResponse::ok(channel_log_level_view(id, logging).await?))
}

#[instrument(name = "clear-channel-log-level", skip_all)]
pub async fn clear_channel_log_level(
    params: ValidatedPath<PathId>,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<ChannelLogLevelView>> {
    let id = params.id;

    let logging = &state.scoped_logging;
    let target = LogOverrideScope::Channel(id);
    logging.require_target(target).await?;
    logging.control.clear_override(target);

    Ok(WebResponse::ok(channel_log_level_view(id, logging).await?))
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
    templates: Data<DriverTemplateReads>,
    imports: Data<Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ImportPreview>>>> {
    let driver = templates
        .repository()?
        .channel_template(params.id)
        .await
        .map_err(NGError::from)?;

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
                    .map_err(transport::parse_error)?;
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
    state: Data<ManagementServices>,
    templates: Data<DriverTemplateReads>,
    arrival: RequestArrival,
    imports: Data<Service>,
) -> WebResult<RequestInput<WebResult<WebResponse<CommitResult>>>> {
    let driver = templates
        .repository()?
        .channel_template(params.id)
        .await
        .map_err(import::commit_template_error)?;

    let uploaded = imports.upload(&arrival, &mut multipart).await?;
    let channel_id = params.id;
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
                    import::validate_for_commit(&template, rows, &locale, limits, check)?;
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
    let result = state.device_commands.create_devices(input).await;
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
                    Value::Object(ref m) if m.is_empty()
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
                .unwrap_or(Value::Object(Map::new()));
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
                    Value::Object(ref m) if m.is_empty()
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
                .unwrap_or(Value::Object(Map::new()));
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
    templates: Data<DriverTemplateReads>,
    imports: Data<Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<ImportPreview>>>> {
    let driver = templates
        .repository()?
        .channel_template(params.id)
        .await
        .map_err(NGError::from)?;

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
                    .map_err(transport::parse_error)?;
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
    state: Data<ManagementServices>,
    templates: Data<DriverTemplateReads>,
    arrival: RequestArrival,
    imports: Data<Service>,
) -> WebResult<RequestInput<WebResult<WebResponse<CommitResult>>>> {
    let driver = templates
        .repository()?
        .channel_template(params.id)
        .await
        .map_err(import::commit_template_error)?;

    let uploaded = imports.upload(&arrival, &mut multipart).await?;
    let channel_id = params.id;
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
                    import::validate_for_commit(&template, rows, &locale, limits, check)?;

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

                let mut devices = Vec::with_capacity(grouped.len());

                for group_rows in grouped.into_values() {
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

                    // Build point rows without cloning: consume owned `ValidatedRow` values and remove keys in-place.
                    let mut points = Vec::with_capacity(row_iter.len() + 1);

                    for row in iter::once(first_row).chain(row_iter) {
                        let mut point_row_values = row.values;
                        point_row_values.remove("device_name");
                        point_row_values.remove("device_type");
                        point_row_values.remove("device_driver_config");

                        // Ensure driver_config exists (for point-level driver config)
                        if !point_row_values.contains_key("driver_config") {
                            point_row_values
                                .insert("driver_config".to_string(), Value::Object(Map::new()));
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
                        points.push(point);
                    }

                    devices.push(ImportedDevicePoints {
                        device: new_device,
                        points,
                    });
                }

                Ok(PreparedDevicePointsCommit {
                    total_rows,
                    warn_count,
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

    let parts = prepared.into_parts();
    let PreparedDevicePointsCommit {
        total_rows,
        warn_count,
        devices,
        errors,
    } = parts.value;
    let inserted = devices.iter().map(|device| 1 + device.points.len()).sum();
    let invalid_row_count = errors
        .iter()
        .map(|error| error.row)
        .collect::<HashSet<_>>()
        .len();
    let result = state
        .channel_commands
        .import_device_points(parts.retention.wrap(devices))
        .await;
    Ok(result.map(|result| {
        result
            .map(|()| {
                WebResponse::ok(CommitResult {
                    total_rows,
                    valid: total_rows.saturating_sub(invalid_row_count),
                    invalid: invalid_row_count,
                    warn: warn_count,
                    inserted,
                    errors: errors.into_iter().take(50).collect(),
                })
            })
            .map_err(WebError::from)
    }))
}

/// Retry a failed/pending configuration without incrementing its desired revision.
pub async fn activate(
    params: ValidatedPath<PathId>,
    body: ValidatedJson<ActivateRequest>,
    state: Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<ConfigurationView>>>> {
    let body = body.into_inner();
    let revision = u64::from(body.expected_revision);
    let receiving = body.into_parts().retention;
    state
        .channel_commands
        .activate_channel(params.id, revision)
        .await?;
    let reader = state.topology.reader()?;
    let snapshot = receiver::load(reader, ChannelRead::Detail(params.id), &receiving).await?;
    let channel = receiver::receive_metadata(snapshot)?;
    Ok(channel.map(|channel| {
        channel.configuration.map(WebResponse::ok).ok_or_else(|| {
            WebError::InternalError("configuration activation evidence is missing".into())
        })
    }))
}

/// Share the exact policy between route enforcement and operator-facing capabilities.
fn activation_permission() -> Permission {
    Permission::operation(EntityType::Channel, Operation::Write, "channel:write")
}

fn activation_rule() -> Result<Box<dyn PermRule>, RBACError> {
    Ok(Box::new(has_permission(activation_permission())))
}

async fn activation_allowed(
    context: RequestContext,
    state: &ManagementServices,
) -> WebResult<bool> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    activation_rule()
        .map_err(|error| WebError::InternalError(error.to_string()))?
        .check(
            "POST",
            "/channel/{id}/activate",
            AuthorizationContext {
                principal: Arc::new(principal),
                authority: Arc::clone(&state.authentication),
            },
        )
        .await
        .map_err(|error| WebError::InternalError(error.to_string()))
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/channel/channel_page/mod.rs"]
mod receiving_tests;
