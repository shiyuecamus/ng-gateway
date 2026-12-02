mod receiver;

use crate::{
    extractors::{query::page_window, ValidatedPath, ValidatedQuery},
    ingress::RequestArrival,
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{error::WebError, WebResponse, WebResult},
    DriverReads, DriverTemplateReads, ManagementServices,
};
use actix_multipart::Multipart;
use actix_web::{
    http::{header, Method},
    web, HttpResponse,
};
use ng_gateway_contracts::management::driver::{DriverPageRequest, DriverPageView};
use ng_gateway_domain::{
    domain::{
        common::PathId,
        driver::{DriverInfo, DriverPageQuery, NewDriver, PathEntityId, TemplateQuery},
        native_artifact::{DriverProbeInfo, PluginKind},
    },
    enums::common::{EntityType, Operation, SourceType},
    error::{rbac::RBACError, storage::StorageError},
    ports::driver_read::{DriverRead, DriverRows},
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    settings::{CUSTOM_DIR, DRIVER_DIR},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::admission::DataLease;
use ng_gateway_sdk::ui_schema::{DriverSchemas, FlattenEntity, TemplateMetadata};
use std::{ops::ControlFlow, path::PathBuf};
use tokio::fs::File;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/driver";

impl DriverReads {
    async fn receive<T>(
        &self,
        selection: DriverRead,
        input: RequestInput<()>,
        render: impl Fn(&dyn DriverRows, RequestInput<()>) -> RequestInput<WebResult<T>>,
    ) -> RequestInput<WebResult<T>> {
        let reader = match self.repository() {
            Ok(reader) => reader,
            Err(error) => return input.map(|()| Err(error.into())),
        };
        let mut reply = None;
        let verdict = reader
            .read(selection, &input, &mut |rows| {
                reply = Some(render(rows, input.context()));
            })
            .await;
        match verdict {
            Ok(true) => reply
                .unwrap_or_else(|| input.map(|()| Err(StorageError::StorageUnavailable.into()))),
            Ok(false) => input.map(|()| Err(WebError::NotFound(EntityType::Driver.to_string()))),
            Err(error) => input.map(|()| Err(error.into())),
        }
    }
}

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
    cfg.route(
        "/install",
        web::post().to(crate::response::handler::RetainedHandler(install)),
    )
    .route("/probe", web::post().to(probe))
    .route(
        "/list",
        web::get().to(crate::response::handler::RetainedHandler(list)),
    )
    .route(
        "/page",
        web::get().to(crate::response::handler::RetainedHandler(page)),
    )
    .route(
        "/detail/{id}",
        web::get().to(crate::response::handler::RetainedHandler(get_by_id)),
    )
    .route("/metadata/{id}", web::get().to(get_metadata_by_id))
    .route("/referenced/{id}", web::get().to(is_referenced))
    .route(
        "/template/{id}/{entity}",
        web::get().to(crate::response::handler::RetainedHandler(download_template)),
    )
    .route(
        "/{id}",
        web::delete().to(crate::response::handler::RetainedHandler(uninstall)),
    );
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
#[instrument(name = "init-driver-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
    drivers: web::Data<DriverReads>,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<DriverInfo>>>>> {
    let input = arrival.fixed(())?;
    Ok(drivers
        .receive(DriverRead::List, input, receiver::receive_list)
        .await)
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
/// - `WebResult<WebResponse<DriverPageView>>`: Success or error result
///
/// # Errors
/// - Internal Server Error (500): When page fails
pub async fn page(
    params: ValidatedQuery<DriverPageRequest>,
    drivers: web::Data<DriverReads>,
) -> RequestInput<WebResult<WebResponse<DriverPageView>>> {
    let input = params.into_inner();
    let receiving = input.context();
    match input
        .map(|params| page_query(params, receiving.storage_credit()))
        .transpose()
    {
        Ok(query) => {
            let parts = query.into_parts();
            drivers
                .receive(
                    DriverRead::Page(parts.value),
                    parts.retention.wrap(()),
                    receiver::receive_page,
                )
                .await
        }
        Err(error) => error.map(Err),
    }
}

/// Validate paging and move the exact artifact filters into persistence.
fn page_query(params: DriverPageRequest, receiving: &DataLease) -> WebResult<DriverPageQuery> {
    Ok(DriverPageQuery {
        window: page_window(params.window(), receiving)?,
        name: params.name,
        driver_type: params.driver_type,
        source: params.source.map(|code| code as i16),
        version: params.version,
        sdk_version: params.sdk_version,
        os_type: params.os_type.map(|code| code as i16),
        os_arch: params.os_arch.map(|code| code as i16),
    })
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
    drivers: web::Data<DriverReads>,
) -> WebResult<RequestInput<WebResult<WebResponse<DriverInfo>>>> {
    let input = arrival.fixed(())?;
    Ok(drivers
        .receive(DriverRead::Detail(req.id), input, receiver::receive_detail)
        .await)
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
    state: web::Data<ManagementServices>,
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
            let probe = state
                .driver_commands
                .probe_driver(temp_path.as_path())
                .await?;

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
            };

            if state
                .driver_registrations()?
                .has_version(&driver.driver_type, &driver.version)
                .await?
            {
                return Err(WebError::BadRequest(
                    "duplicate entity for driver type and version".to_string(),
                ));
            }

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
            let created = state
                .driver_registrations()?
                .register(driver, context.storage_credit())
                .await?;
            // A failed activation keeps its published registration and artifact visible for diagnosis.
            state
                .driver_commands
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
    state: web::Data<ManagementServices>,
    drivers: web::Data<DriverReads>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = arrival.fixed(req.id)?;
    let mut decoded = Ok(None);
    let existing = drivers
        .repository()?
        .read(DriverRead::Detail(req.id), &input.context(), &mut |rows| {
            rows.visit(&mut |driver| {
                decoded = driver.installation_source().map(Some);
                ControlFlow::Break(())
            });
        })
        .await;
    match existing.and_then(|present| decoded.map(|source| (present, source))) {
        Ok((true, Some(SourceType::BuiltIn))) => {
            return Ok(input.map(|_| {
                Err(WebError::BadRequest(
                    "Cannot uninstall built-in driver".to_string(),
                ))
            }))
        }
        Ok((true, Some(_))) => {}
        Ok((true, None)) => {
            return Ok(input.map(|_| {
                Err(WebError::InternalError(
                    "driver detail snapshot lost its row".into(),
                ))
            }))
        }
        Ok((false, _)) => {
            return Ok(input.map(|_| Err(WebError::NotFound(EntityType::Driver.to_string()))))
        }
        Err(error) => return Ok(input.map(|_| Err(error.into()))),
    }
    Ok(state
        .driver_commands
        .uninstall_driver(input)
        .await
        .map(|result| {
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
    state: web::Data<ManagementServices>,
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
    let meta = state.driver_commands.probe_driver(temp_path).await?;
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
pub async fn is_referenced(
    req: ValidatedPath<PathId>,
    drivers: web::Data<DriverReads>,
) -> WebResult<WebResponse<bool>> {
    Ok(WebResponse::ok(
        drivers.repository()?.is_referenced(req.id).await?,
    ))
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
    templates: web::Data<DriverTemplateReads>,
) -> WebResult<WebResponse<DriverSchemas>> {
    let source = templates
        .repository()?
        .template_source(req.id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Driver.to_string()))?;
    Ok(WebResponse::ok(
        serde_json::from_value(source.metadata).map_err(|e| {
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
    templates: web::Data<DriverTemplateReads>,
    imports: web::Data<crate::api::boot::import::transport::Service>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<HttpResponse>>> {
    let query = query.into_inner();
    if query.locale.is_none() {
        query
            .reserve("zh-CN".len())
            .map_err(crate::ingress::input_error)?;
    }
    let driver = templates
        .repository()?
        .template_source(path.id)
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
#[path = "../../../../tests/unit/api/boot/driver/driver/mod.rs"]
mod receiving_tests;
