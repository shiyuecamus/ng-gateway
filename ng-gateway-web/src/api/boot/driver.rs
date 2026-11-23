mod receiver;

use crate::extractors::{ValidatedPath, ValidatedQuery};
use crate::ingress::RequestArrival;
use crate::{
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_multipart::Multipart;
use actix_web::{
    http::{header, Method},
    web, HttpResponse,
};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{
    domain::{
        common::{PageResult, PathId},
        driver::{DriverInfo, DriverPageParams, NewDriver, PathEntityId, TemplateQuery},
    },
    enums::common::{EntityType, Operation, SourceType},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    settings::{CUSTOM_DIR, DRIVER_DIR},
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::{channel::ChannelRepository, driver::DriverRepository};
use ng_gateway_sdk::{
    plugin_identity::PluginKind,
    southward::probe::DriverProbeInfo,
    ui_schema::{DriverSchemas, FlattenEntity, TemplateMetadata},
};
use sea_orm::IntoActiveModel;
use std::{path::PathBuf, sync::Arc};
use tokio::fs::File;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/driver";

/// Configure driver routes
///
/// # Description
/// Registers all driver management endpoints with the Actix web service
///
/// # Routes
/// - POST `/install`: Install a new driver
/// - DELETE `/{id}`: Uninstall a driver
/// - POST `/probe`: Probe a driver
/// - GET `/list`: Retrieve a list of all drivers
/// - GET `/page`: Retrieve paginated list of drivers
/// - GET `/detail/{id}`: Retrieve driver details by ID
/// - GET `/metadata/{id}`: Retrieve driver metadata by ID
/// - GET `/referenced/{id}`: Check if driver is referenced by any channel
/// - GET `/template/{id}/{entity}`: Download template for a driver/entity
/// - POST `/import/{id}/{entity}`: Import an Excel file for a driver/entity
/// - POST `/import/{id}/{entity}/commit`: Import and commit an Excel file for a driver/entity
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/install", web::post().to(install))
        .route("/probe", web::post().to(probe))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/metadata/{id}", web::get().to(get_metadata_by_id))
        .route("/referenced/{id}", web::get().to(is_referenced))
        .route("/template/{id}/{entity}", web::get().to(download_template))
        .route("/{id}", web::delete().to(uninstall));
}

/// Initialize RBAC rules for driver module
///
/// # Description
/// Sets up role-based access control rules for the driver management endpoints
///
/// # Parameters
/// - `router_prefix`: Base URL prefix for all routes
/// - `perm_checker`: Permission checker instance for registering rules
///
/// # Returns
/// - `WebResult<()>`: Success or error result
#[inline]
#[instrument(name = "init-driver-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing driver module RBAC rules...");

    let rules = vec![
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/install"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Driver,
                    Operation::Create,
                )?)
                .or(has_scope("driver:create")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Driver,
                    Operation::Delete,
                )?)
                .or(has_scope("driver:delete")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/probe"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Driver, Operation::Read)?)
                .or(has_scope("driver:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/list"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Driver, Operation::Read)?)
                .or(has_scope("driver:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/page"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Driver, Operation::Read)?)
                .or(has_scope("driver:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/detail/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Driver, Operation::Read)?)
                .or(has_scope("driver:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/metadata/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Driver, Operation::Read)?)
                .or(has_scope("driver:read")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/change-status"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::Driver,
                    Operation::Write,
                )?)
                .or(has_scope("driver:write")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/referenced/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Driver, Operation::Read)?)
                .or(has_scope("driver:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/template/{{id}}/{{entity}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Driver, Operation::Read)?)
                .or(has_scope("driver:read")?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Driver module RBAC rules initialized successfully");
    Ok(())
}

/// Retrieve a list of all drivers
///
/// # Endpoint
/// `GET /api/driver/list`
///
/// # Authorization
/// Requires `SYSTEM_ADMIN` role
///
/// # Returns
/// - `WebResult<WebResponse<Vec<DriverInfo>>>`: Success or error result
pub async fn list(
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<DriverInfo>>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match DriverRepository::list(input.storage_credit()).await {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_list(snapshot, input))
}

/// Retrieve paginated list of drivers
///
/// # Endpoint
/// `GET /api/driver/page`
///
/// # Authorization
/// Requires `SYSTEM_ADMIN` role
///
/// # Returns
/// - `WebResult<WebResponse<PageResult<DriverInfo>>>`: Success or error result
///
/// # Errors
/// - Internal Server Error (500): When page fails
pub async fn page(
    params: ValidatedQuery<DriverPageParams>,
) -> RequestInput<WebResult<WebResponse<PageResult<DriverInfo>>>> {
    let input = params.into_inner();
    let receiving = input.context();
    let result = input
        .then(|params| async { DriverRepository::page(params, receiving.storage_credit()).await })
        .await;
    match result.transpose() {
        Ok(snapshot) => {
            let parts = snapshot.into_parts();
            receiver::receive_page(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
}

/// Retrieve driver details by ID
///
/// # Endpoint
/// `GET /api/driver/detail/{id}`
///
/// # Authorization
/// Requires `SYSTEM_ADMIN` role
///
/// # Returns
/// - `WebResult<WebResponse<DriverInfo>>>`: Success or error result
///
/// # Errors
/// - Not Found (404): When driver is not found
/// - Internal Server Error (500): When get by id fails
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<DriverInfo>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match DriverRepository::detail(req.id, input.storage_credit()).await {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            return Ok(input.map(|()| Err(WebError::NotFound(EntityType::Driver.to_string()))))
        }
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_detail(snapshot, input))
}

/// Upload and install a new driver
///
/// # Endpoint
/// `POST /api/driver/install`
///
/// # Authorization
/// Requires `SYSTEM_ADMIN` role
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: Success or error result
///
/// # Errors
/// - Bad Request (400): When driver is built-in
/// - Unprocessable Entity (422) for an incompatible platform or driver identity
/// - Internal Server Error (500) for an internal install failure
pub async fn install(
    mut multipart: Multipart,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = arrival.fixed(())?;
    let context = input.context();
    Ok(input
        .then(|()| async move {
            // Save upload to target directory as temporary file (auto-cleanup on failure)
            let (temp_file, upload_permit) = super::native_upload::receive(
                &mut multipart,
                &arrival,
                &state,
                PluginKind::Southward,
                Some(PathBuf::from(DRIVER_DIR).join(CUSTOM_DIR)),
            )
            .await?;
            let temp_path = temp_file.path().to_path_buf();

            // Probe library (platform/API gates), includes checksum/size/os/arch
            let probe = state.gateway.probe_driver(temp_path.as_path()).await?;

            // Generate final filename based on UUID
            let ext = temp_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("dylib");
            let final_filename = format!("{}.{}", uuid::Uuid::new_v4(), ext);
            let final_path = PathBuf::from(DRIVER_DIR)
                .join(CUSTOM_DIR)
                .join(&final_filename);

            let driver = NewDriver {
                name: probe.name,
                description: probe.description,
                driver_type: probe.driver_type.to_ascii_lowercase(),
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

            state.validator.validate(&driver, Operation::Create).await?;

            // Publish and synchronize the artifact before any database reference or runtime factory.
            let published = temp_file.persist(&final_path).map_err(|error| {
                WebError::InternalError(format!(
                    "Failed to publish driver artifact: {}",
                    error.error
                ))
            })?;
            published.sync_all()?;
            let parent = final_path
                .parent()
                .ok_or_else(|| WebError::InternalError("Driver artifact has no parent".into()))?;
            File::open(parent).await?.sync_all().await?;
            let created = DriverRepository::create(
                driver,
                &ng_gateway_repository::get_db_connection().await?,
                context.storage_credit(),
            )
            .await
            .map_err(|error| WebError::from(error.into_received_error(context.storage_credit())))?;
            // A failed activation keeps its published registration and artifact visible for diagnosis.
            state
                .gateway
                .install_driver(context.map(|()| created.id))
                .await
                .into_parts()
                .value
                .map_err(WebError::from)?;
            drop(upload_permit);
            Ok(WebResponse::ok(true))
        })
        .await)
}

/// Uninstall a driver
///
/// # Endpoint
/// `DELETE /api/driver/{id}`
///
/// # Authorization
/// Requires `SYSTEM_ADMIN` role
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: Success or error result
///
/// # Errors
/// - Bad Request (400): When driver is built-in
/// - Internal Server Error (500): When uninstall fails
pub async fn uninstall(
    req: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = arrival.fixed(req.id)?;
    let existing = DriverRepository::read_by_id(
        &ng_gateway_repository::get_db_connection().await?,
        req.id,
        input.storage_credit(),
    )
    .await;
    let existing_driver = match existing {
        Ok(Some(driver)) => driver,
        Ok(None) => {
            return Ok(input.map(|_| Err(WebError::NotFound(EntityType::Driver.to_string()))))
        }
        Err(error) => return Ok(input.map(|_| Err(receiver::failure(error)))),
    };
    if existing_driver.source == SourceType::BuiltIn {
        return Ok(input.map(|_| {
            Err(WebError::BadRequest(
                "Cannot uninstall built-in driver".to_string(),
            ))
        }));
    }
    drop(existing_driver);
    Ok(state.gateway.uninstall_driver(input).await.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    }))
}

/// Probe a driver
///
/// # Endpoint
/// `POST /api/driver/probe`
///
/// # Authorization
/// Requires `SYSTEM_ADMIN` role
///
/// # Returns
/// - `WebResult<WebResponse<DriverProbeInfo>>`: Success or error result
///
/// # Errors
/// - Internal Server Error (500): When probe fails
pub async fn probe(
    mut multipart: Multipart,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<WebResponse<DriverProbeInfo>> {
    // Save to system temp directory (auto-cleanup after probe)
    let (temp_file, upload_permit) = super::native_upload::receive(
        &mut multipart,
        &arrival,
        &state,
        PluginKind::Southward,
        None,
    )
    .await?;
    let temp_path = temp_file.path();
    let meta = state.gateway.probe_driver(temp_path).await?;
    drop(temp_file);
    drop(upload_permit);
    Ok(WebResponse::ok(meta))
}

/// Check if driver is referenced by any channel
///
/// # Endpoint
/// `GET /api/driver/referenced/{id}`
///
/// # Authorization
/// Requires `SYSTEM_ADMIN` role
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: Success or error result
pub async fn is_referenced(req: ValidatedPath<PathId>) -> WebResult<WebResponse<bool>> {
    let count = ChannelRepository::count_by_driver_id(req.id).await?;
    Ok(WebResponse::ok(count > 0))
}

/// Get UI metadata (schema) for a given driverType.
/// Source of truth: DB stored driver schemas.
/// # Endpoint
/// `GET /api/driver/metadata/{driver_id}`
///
/// # Authorization
/// Requires `SYSTEM_ADMIN` role
///
/// # Returns
/// - `WebResult<WebResponse<DriverSchemas>>`: Success or error result
///
/// # Errors
/// - Not Found (404): When driver is not found
/// - Internal Server Error (500): When get metadata by type fails
pub async fn get_metadata_by_id(
    req: ValidatedPath<PathId>,
) -> WebResult<WebResponse<DriverSchemas>> {
    let list =
        DriverRepository::find_by_id(&ng_gateway_repository::get_db_connection().await?, req.id)
            .await?;
    let model = list.ok_or(WebError::NotFound(EntityType::Driver.to_string()))?;
    Ok(WebResponse::ok(
        serde_json::from_value(model.metadata).map_err(|e| {
            WebError::InternalError(format!("Invalid driver schemas for {}: {}", req.id, e))
        })?,
    ))
}

/// Download Excel template for a driver/entity with localized headers.
/// # Endpoint
/// `GET /api/driver/template/{id}/{entity}`
///
/// # Authorization
/// Requires `SYSTEM_ADMIN` role
///
/// # Returns
/// - `WebResult<HttpResponse>`: Success or error result
///
/// # Errors
/// - Not Found (404): When driver is not found
/// - Internal Server Error (500): When download template fails
pub async fn download_template(
    path: ValidatedPath<PathEntityId>,
    query: ValidatedQuery<TemplateQuery>,
    database: Option<web::Data<sea_orm::DatabaseConnection>>,
    imports: web::Data<crate::api::boot::import::transport::Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<HttpResponse>>> {
    let query = query.into_inner();
    if query.locale.is_none() {
        query
            .reserve("zh-CN".len())
            .map_err(crate::ingress::input_error)?;
    }
    let database = super::import::read_database(database).await?;
    let driver = DriverRepository::find_by_id(&database, path.id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Driver.to_string()))?;
    let entity = FlattenEntity::try_from(path.entity.as_str())
        .map_err(|error| WebError::BadRequest(error.to_string()))?;
    let name_peak = driver
        .driver_type
        .len()
        .checked_add(path.entity.len())
        .and_then(|n| n.checked_add(64))
        .and_then(|n| n.checked_mul(2))
        .ok_or(WebError::TooManyRequests)?;
    query
        .reserve(name_peak)
        .map_err(crate::ingress::input_error)?;
    let filename = if path.entity.eq_ignore_ascii_case("device-points") {
        format!("{}_device_points_template.xlsx", driver.driver_type)
    } else {
        format!(
            "{}_{}_template.xlsx",
            driver.driver_type,
            path.entity.to_ascii_lowercase()
        )
    };
    let metadata = TemplateMetadata {
        driver_type: driver.driver_type,
        driver_version: Some(driver.version),
        boot_contract: driver.boot_contract,
        entity: entity.to_string(),
        locale: String::new(),
    };
    let output = imports
        .export_template(&arrival, query, driver.metadata, metadata, entity)
        .await;
    match output.transpose() {
        Err(error) => Ok(error.map(Err)),
        Ok(bytes) => {
            let context = bytes.context();
            let body = bytes::Bytes::from_owner(super::import::ExportBody::from(bytes));
            Ok(context.map(|()| {
                Ok(HttpResponse::Ok()
                    .insert_header((
                        header::CONTENT_TYPE,
                        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                    ))
                    .insert_header((
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{filename}\""),
                    ))
                    .body(body))
            }))
        }
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;
    use actix_web::{test, App, HttpResponse};

    #[actix_web::test]
    async fn fixed_driver_routes_resolve_before_the_dynamic_delete_route() {
        let app = test::init_service(
            App::new().service(
                web::scope(ROUTER_PREFIX)
                    .wrap_fn(|request, _| {
                        let route = request.match_pattern().unwrap_or_default();
                        std::future::ready(
                            Ok(request.into_response(HttpResponse::Ok().body(route))),
                        )
                    })
                    .configure(configure_routes),
            ),
        )
        .await;
        for (uri, expected) in [
            ("/driver/list", "/driver/list"),
            ("/driver/page", "/driver/page"),
            ("/driver/metadata/7", "/driver/metadata/{id}"),
        ] {
            let response =
                test::call_and_read_body(&app, test::TestRequest::get().uri(uri).to_request())
                    .await;
            assert_eq!(response, expected.as_bytes());
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/driver/driver.rs"]
mod receiving_tests;
