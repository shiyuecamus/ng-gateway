use serde_json::Value;
use uuid::Uuid;
use web::{Data, ServiceConfig};
pub(super) mod receiver;

use crate::{
    api::boot::native_upload,
    extractors::{query::page_window, ValidatedPath, ValidatedQuery},
    ingress::RequestArrival,
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{error::WebError, handler, WebResponse, WebResult},
    ManagementServices,
};
use actix_multipart::Multipart;
use actix_web::{http::Method, web};
use ng_gateway_contracts::management::plugin::{PluginPageRequest, PluginPageView};
use ng_gateway_domain::{
    domain::{
        common::PathId,
        native_artifact::{NorthwardProbeInfo, PluginKind},
        plugin::{NewPlugin, PluginArtifact, PluginInfo, PluginPageQuery},
    },
    enums::common::{EntityType, Operation, SourceType},
    error::{rbac::RBACError, storage::StorageError, StorageResult},
    lifecycle::ApplicationReadiness,
    ports::artifact_publication::PublicationOutcome,
    ports::{
        plugin_read::{PluginArtifactReader, PluginRead, PluginReader, PluginRows},
        plugin_registration::PluginRegistrationStore,
    },
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    settings::{CUSTOM_DIR, PLUGIN_DIR},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/plugin";

/// Management access to the exact installed plugin catalogue.
pub(crate) struct PluginCatalog {
    repository: Arc<dyn PluginReader>,
    artifacts: Arc<dyn PluginArtifactReader>,
    registrations: Arc<dyn PluginRegistrationStore>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl PluginCatalog {
    /// Bind installed catalogue capabilities to the current HTTP process readiness.
    pub(crate) fn new(
        repository: Arc<dyn PluginReader>,
        artifacts: Arc<dyn PluginArtifactReader>,
        registrations: Arc<dyn PluginRegistrationStore>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self {
            repository,
            artifacts,
            registrations,
            readiness,
        }
    }

    fn require_ready(&self) -> StorageResult<()> {
        if self.readiness.is_ready() {
            Ok(())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }

    async fn artifact(&self, id: i32) -> StorageResult<Option<PluginArtifact>> {
        self.require_ready()?;
        self.artifacts.artifact(id).await
    }

    async fn metadata(&self, id: i32) -> StorageResult<Option<Value>> {
        self.require_ready()?;
        self.artifacts.metadata(id).await
    }

    fn registrations(&self) -> StorageResult<&dyn PluginRegistrationStore> {
        self.require_ready()?;
        Ok(self.registrations.as_ref())
    }

    /// Decode each selected native row while its admission receipt remains live.
    pub(super) async fn receive<T>(
        &self,
        selection: PluginRead,
        input: RequestInput<()>,
        render: impl Fn(&dyn PluginRows, RequestInput<()>) -> RequestInput<WebResult<T>>,
    ) -> RequestInput<WebResult<T>> {
        if let Err(error) = self.require_ready() {
            return input.map(|()| Err(error.into()));
        }
        let mut reply = None;
        let verdict = self
            .repository
            .read(selection, &input, &mut |rows| {
                reply = Some(render(rows, input.context()));
            })
            .await;
        match verdict {
            Ok(true) => reply
                .unwrap_or_else(|| input.map(|()| Err(StorageError::StorageUnavailable.into()))),
            Ok(false) => input.map(|()| Err(WebError::NotFound(EntityType::Plugin.to_string()))),
            Err(error) => input.map(|()| Err(receiver::failure(error))),
        }
    }
}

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
pub(crate) fn configure_routes(cfg: &mut ServiceConfig) {
    cfg.route("/install", web::post().to(install))
        .route("/probe", web::post().to(probe))
        .route("/list", web::get().to(handler::RetainedHandler(list)))
        .route("/page", web::get().to(handler::RetainedHandler(page)))
        .route(
            "/detail/{id}",
            web::get().to(handler::RetainedHandler(get_by_id)),
        )
        .route("/metadata/{id}", web::get().to(get_metadata_by_id))
        .route("/referenced/{id}", web::get().to(is_referenced))
        .route("/{id}", web::delete().to(uninstall));
}

/// Initialize RBAC rules for northward plugin module
#[instrument(name = "init-northward-plugin-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
    state: Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<PluginInfo>>>>> {
    let input = arrival.fixed(())?;
    Ok(state
        .plugins
        .receive(PluginRead::List, input, receiver::receive_list)
        .await)
}

/// Receive a page after the native query surface has admitted its actual input text.
pub async fn page(
    params: ValidatedQuery<PluginPageRequest>,
    state: Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<PluginPageView>>> {
    let input = params.into_inner();
    let receiving = input.context();
    match input
        .map(|params| page_query(params, receiving.storage_credit()))
        .transpose()
    {
        Ok(query) => {
            let parts = query.into_parts();
            state
                .plugins
                .receive(
                    PluginRead::Page(parts.value),
                    parts.retention.wrap(()),
                    receiver::receive_page,
                )
                .await
        }
        Err(error) => error.map(Err),
    }
}

/// Validate paging and move the exact artifact filters into persistence.
fn page_query(params: PluginPageRequest, receiving: &DataLease) -> WebResult<PluginPageQuery> {
    Ok(PluginPageQuery {
        window: page_window(params.window(), receiving)?,
        name: params.name,
        plugin_type: params.plugin_type,
        source: params.source.map(|code| code as i16),
        version: params.version,
        sdk_version: params.sdk_version,
        os_type: params.os_type.map(|code| code as i16),
        os_arch: params.os_arch.map(|code| code as i16),
    })
}

/// Preserve the original NORTHWARD_PLUGIN missing-row response after full lookup.
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    arrival: RequestArrival,
    state: Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<PluginInfo>>>> {
    let input = arrival.fixed(())?;
    Ok(state
        .plugins
        .receive(PluginRead::Detail(req.id), input, receiver::receive_detail)
        .await)
}

/// Upload and install a new northward plugin.
/// An incompatible platform or plugin identity returns HTTP 422 before registration.
pub async fn install(
    mut multipart: Multipart,
    state: Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<WebResponse<bool>> {
    // Save upload to target directory as temporary file
    let (temp_file, upload_permit) = native_upload::receive(
        &mut multipart,
        &arrival,
        &state,
        PluginKind::Northward,
        Some(state.paths.resolve(PLUGIN_DIR).join(CUSTOM_DIR)),
    )
    .await?;
    let input = arrival.fixed(())?;
    let result = arrival
        .run_input(input, move |(), _| async move {
            let temp_path = temp_file.path().to_path_buf();

            // Probe library
            let probe = state
                .plugin_commands
                .probe_plugin(temp_path.as_path())
                .await?;

            // Generate final filename based on UUID
            let ext = temp_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("dylib");
            let final_filename = format!("{}.{}", Uuid::new_v4(), ext);
            let installed_path = PathBuf::from(PLUGIN_DIR)
                .join(CUSTOM_DIR)
                .join(&final_filename);

            let final_path = state.paths.resolve(&installed_path);
            let registered_path = installed_path.to_str().ok_or_else(|| {
                WebError::InternalError("Native artifact path must be UTF-8".into())
            })?;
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
                path: registered_path.to_owned(),
                checksum: probe.checksum,
                metadata: serde_json::to_value(&probe.metadata)
                    .map_err(|e| WebError::InternalError(e.to_string()))?,
            };
            let registrations = state.plugins.registrations()?;
            if registrations
                .has_version(&plugin.plugin_type, &plugin.version)
                .await?
            {
                return Err(WebError::Conflict(
                    "duplicate entity for plugin type and version".into(),
                ));
            }
            let checksum = plugin.checksum.clone();
            let marker =
                native_upload::publish(temp_file, &final_path, &checksum, registrations).await?;
            let id = match registrations.register(plugin).await {
                Ok(id) => {
                    marker.resolve(PublicationOutcome::Registered).await?;
                    id
                }
                Err(error) => {
                    native_upload::registration_failure(marker, error, || {
                        registrations.registered_artifact(registered_path, &checksum)
                    })
                    .await?
                }
            };
            state
                .plugin_commands
                .install_plugin(id, &final_path)
                .await?;
            drop(upload_permit);
            Ok(WebResponse::ok(true))
        })
        .await;
    result.into_parts().value
}

/// Uninstall a northward plugin
pub async fn uninstall(
    req: ValidatedPath<PathId>,
    state: Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<WebResponse<bool>> {
    let existing_plugin = state
        .plugins
        .artifact(req.id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Plugin.to_string()))?;

    // Check if the plugin is a built-in plugin
    if existing_plugin.source == SourceType::BuiltIn {
        return Err(WebError::BadRequest(
            "Cannot uninstall built-in plugin".to_string(),
        ));
    }

    let input = arrival.fixed(req.id)?;
    arrival
        .run_input(input, move |id, _| async move {
            let path = state.plugins.registrations()?.remove(id).await?;
            state
                .plugin_commands
                .uninstall_plugin(id, Path::new(&path))
                .await?;
            Ok(WebResponse::ok(true))
        })
        .await
        .into_parts()
        .value
}

/// Probe a northward plugin
pub async fn probe(
    mut multipart: Multipart,
    state: Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<WebResponse<NorthwardProbeInfo>> {
    // Save to system temp directory
    let (temp_file, upload_permit) = native_upload::receive(
        &mut multipart,
        &arrival,
        &state,
        PluginKind::Northward,
        None,
    )
    .await?;
    let temp_path = temp_file.path();
    let meta = state.plugin_commands.probe_plugin(temp_path).await?;
    drop(temp_file);
    drop(upload_permit);
    Ok(WebResponse::ok(meta))
}

/// Check if plugin is referenced by any app
pub async fn is_referenced(
    req: ValidatedPath<PathId>,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<bool>> {
    Ok(WebResponse::ok(
        state.app_reads.references_plugin(req.id).await?,
    ))
}

/// Get UI metadata (schema) for a given plugin
pub async fn get_metadata_by_id(
    req: ValidatedPath<PathId>,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<Value>> {
    let metadata = state
        .plugins
        .metadata(req.id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Plugin.to_string()))?;
    Ok(WebResponse::ok(metadata))
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/plugin/plugin/mod.rs"]
mod receiving_tests;
