pub(super) mod receiver;

use crate::{
    extractors::{ValidatedPath, ValidatedQuery},
    ingress::RequestArrival,
};
use crate::{
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_multipart::Multipart;
use actix_web::{http::Method, web};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    domain::{
        common::{PageResult, PathId},
        plugin::{NewPlugin, PluginInfo, PluginPageParams},
    },
    enums::common::{EntityType, Operation, SourceType},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    settings::{CUSTOM_DIR, PLUGIN_DIR},
    web::{input::RequestInput, WebResponse},
    PermChecker,
};
use ng_gateway_repository::{app::AppRepository, plugin::PluginRepository};
use ng_gateway_sdk::{northward::probe::NorthwardProbeInfo, plugin_identity::PluginKind};
use sea_orm::{DatabaseConnection, IntoActiveModel};
use std::{path::PathBuf, sync::Arc};
use tokio::fs::File;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/plugin";

/// Configure northward plugin routes
///
/// # Description
/// Registers all northward plugin management endpoints with the Actix web service
///
/// # Routes
/// - POST `/install`: Install a new northward plugin
/// - DELETE `/{id}`: Uninstall a northward plugin
/// - POST `/probe`: Probe a northward plugin
/// - GET `/list`: Retrieve a list of all northward plugins
/// - GET `/page`: Retrieve paginated list of northward plugins
/// - GET `/detail/{id}`: Retrieve northward plugin details by ID
/// - GET `/metadata/{id}`: Retrieve northward plugin metadata by ID
/// - GET `/referenced/{id}`: Check if plugin is referenced by any app
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/install", web::post().to(install))
        .route("/probe", web::post().to(probe))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/metadata/{id}", web::get().to(get_metadata_by_id))
        .route("/referenced/{id}", web::get().to(is_referenced))
        .route("/{id}", web::delete().to(uninstall));
}

/// Initialize RBAC rules for northward plugin module
#[inline]
#[instrument(name = "init-northward-plugin-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing northward plugin module RBAC rules...");

    let rules = vec![
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/install"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Plugin,
                    Operation::Create,
                )?)
                .or(has_scope("northward-plugin:create")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Plugin,
                    Operation::Delete,
                )?)
                .or(has_scope("northward-plugin:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/probe"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Plugin, Operation::Read)?)
                .or(has_scope("northward-plugin:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/list"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Plugin, Operation::Read)?)
                .or(has_scope("northward-plugin:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/page"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Plugin, Operation::Read)?)
                .or(has_scope("northward-plugin:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/detail/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Plugin, Operation::Read)?)
                .or(has_scope("northward-plugin:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/metadata/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Plugin, Operation::Read)?)
                .or(has_scope("northward-plugin:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/referenced/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Plugin, Operation::Read)?)
                .or(has_scope("northward-plugin:read")?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Northward plugin module RBAC rules initialized successfully");
    Ok(())
}

/// Receive the complete plugin list in its original request domain.
pub async fn list(
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<PluginInfo>>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match PluginRepository::list(input.storage_credit()).await {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_list(snapshot, input))
}

/// Receive a page after the native query surface has admitted its actual input text.
pub async fn page(
    params: ValidatedQuery<PluginPageParams>,
) -> RequestInput<WebResult<WebResponse<PageResult<PluginInfo>>>> {
    let input = params.into_inner();
    let receiving = input.context();
    let result = input
        .then(|params| async { PluginRepository::page(params, receiving.storage_credit()).await })
        .await;
    match result.transpose() {
        Ok(snapshot) => {
            let parts = snapshot.into_parts();
            receiver::receive_page(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
}

/// Preserve the original NORTHWARD_PLUGIN missing-row response after full lookup.
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<PluginInfo>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match PluginRepository::detail(req.id, input.storage_credit()).await {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            return Ok(input.map(|()| Err(WebError::NotFound(EntityType::Plugin.to_string()))))
        }
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_detail(snapshot, input))
}

/// Upload and install a new northward plugin.
/// An incompatible platform or plugin identity returns HTTP 422 before registration.
pub async fn install(
    mut multipart: Multipart,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<WebResponse<bool>> {
    // Save upload to target directory as temporary file
    let (temp_file, upload_permit) = super::native_upload::receive(
        &mut multipart,
        &arrival,
        &state,
        PluginKind::Northward,
        Some(PathBuf::from(PLUGIN_DIR).join(CUSTOM_DIR)),
    )
    .await?;
    let temp_path = temp_file.path().to_path_buf();

    // Probe library
    let probe = state.gateway.probe_plugin(temp_path.as_path()).await?;

    // Generate final filename based on UUID
    let ext = temp_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("dylib");
    let final_filename = format!("{}.{}", uuid::Uuid::new_v4(), ext);
    let final_path = PathBuf::from(PLUGIN_DIR)
        .join(CUSTOM_DIR)
        .join(&final_filename);

    let plugin = NewPlugin {
        name: probe.name,
        description: probe.description,
        plugin_type: probe.plugin_type,
        source: SourceType::Custom,
        version: probe.version,
        boot_contract: probe.boot_contract,
        sdk_version: probe.sdk_version,
        os_type: probe.os_type.into(),
        os_arch: probe.os_arch.into(),
        size: probe.size,
        path: final_path.to_string_lossy().to_string(),
        checksum: probe.checksum,
        metadata: serde_json::to_value(&probe.metadata)
            .map_err(|e| WebError::InternalError(e.to_string()))?,
    }
    .into_active_model();

    state.validator.validate(&plugin, Operation::Create).await?;

    let published = temp_file.persist(&final_path).map_err(|error| {
        WebError::InternalError(format!(
            "Failed to publish plugin artifact: {}",
            error.error
        ))
    })?;
    published.sync_all()?;
    let parent = final_path
        .parent()
        .ok_or_else(|| WebError::InternalError("Plugin artifact has no parent".into()))?;
    File::open(parent).await?.sync_all().await?;
    let created = PluginRepository::create::<DatabaseConnection>(plugin, None).await?;
    state
        .gateway
        .install_plugin(created.id, &final_path)
        .await?;
    drop(upload_permit);
    Ok(WebResponse::ok(true))
}

/// Uninstall a northward plugin
pub async fn uninstall(
    req: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<bool>> {
    let existing_plugin = PluginRepository::find_by_id(req.id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Plugin.to_string()))?;

    // Check if the plugin is a built-in plugin
    if existing_plugin.source == SourceType::BuiltIn {
        return Err(WebError::BadRequest(
            "Cannot uninstall built-in plugin".to_string(),
        ));
    }

    let path = PathBuf::from(existing_plugin.path);
    match state.gateway.uninstall_plugin(req.id, path.as_path()).await {
        Ok(_) => {
            PluginRepository::delete::<DatabaseConnection>(req.id, None).await?;
            Ok(WebResponse::ok(true))
        }
        Err(e) => Err(WebError::from(e)),
    }
}

/// Probe a northward plugin
pub async fn probe(
    mut multipart: Multipart,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<WebResponse<NorthwardProbeInfo>> {
    // Save to system temp directory
    let (temp_file, upload_permit) = super::native_upload::receive(
        &mut multipart,
        &arrival,
        &state,
        PluginKind::Northward,
        None,
    )
    .await?;
    let temp_path = temp_file.path();
    let meta = state.gateway.probe_plugin(temp_path).await?;
    drop(temp_file);
    drop(upload_permit);
    Ok(WebResponse::ok(meta))
}

/// Check if plugin is referenced by any app
pub async fn is_referenced(req: ValidatedPath<PathId>) -> WebResult<WebResponse<bool>> {
    Ok(WebResponse::ok(
        AppRepository::exists_by_plugin_id(req.id).await?,
    ))
}

/// Get UI metadata (schema) for a given plugin
pub async fn get_metadata_by_id(
    req: ValidatedPath<PathId>,
) -> WebResult<WebResponse<serde_json::Value>> {
    let model = PluginRepository::find_by_id(req.id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Plugin.to_string()))?;
    Ok(WebResponse::ok(model.metadata))
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/plugin/plugin.rs"]
mod receiving_tests;
