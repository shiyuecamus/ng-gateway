//! Authorized offline IEC engineering; ingestion does not connect or activate a driver.

use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_scope},
    AppState,
};
use actix_multipart::Multipart;
use actix_web::{
    http::{header, Method},
    web, HttpResponse,
};
use futures::StreamExt;
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::engineering::{
        AssetSource, BrowseRequest, CaptureRequest, ComparisonRequest, MappingRequest,
    },
    domain::engineering_goose::SourceRequest,
    domain::engineering_publication::{PublicationRequest, PublishRequest},
    rbac::PermRule,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_sdk::engineering::AssetDigest;
use serde::{de::DeserializeOwned, Deserialize};
use std::sync::Arc;
use tokio::{
    sync::OwnedSemaphorePermit,
    time::{timeout_at, Duration, Instant},
};

/// Single boot route namespace for immutable IEC engineering sources.
pub(super) const ROUTER_PREFIX: &str = "/engineering/iec61850";

/// Register upload, bounded preview and original-source retrieval.
pub(crate) fn configure_routes(configuration: &mut web::ServiceConfig) {
    configuration
        .app_data(web::JsonConfig::default().limit(32 * 1024))
        .route("/status", web::get().to(status))
        .route("/assets", web::post().to(import))
        .route("/documents", web::post().to(import_document))
        .route("/nsd", web::post().to(import_nsd))
        .route("/assets/{digest}", web::get().to(asset_info))
        .route(
            "/channels/{channel_id}/contract",
            web::get().to(current_contract),
        )
        .route("/snapshots", web::post().to(capture))
        .route("/comparisons", web::post().to(compare))
        .route("/goose/source-plans", web::post().to(goose_source_plan))
        .route("/assets/{digest}/preview", web::get().to(preview))
        .route("/assets/{digest}/browse", web::post().to(browse))
        .service(
            web::resource("/assets/{digest}/mapping")
                .app_data(web::JsonConfig::default().limit(4 * 1024 * 1024))
                .route(web::post().to(mapping)),
        )
        .route("/assets/{digest}/original", web::get().to(original));
    configuration
        .route(
            "/assets/{digest}/publication-preview",
            web::post().to(publication_preview),
        )
        .route("/assets/{digest}/publish", web::post().to(publish));
}

/// Imports and reads require explicit management scope or the administrator role.
pub(crate) async fn init_rbac_rules(
    prefix: &str,
    permissions: &NGPermChecker,
) -> WebResult<(), RBACError> {
    for suffix in [
        "/status",
        "/assets/{digest}",
        "/channels/{channel_id}/contract",
        "/assets/{digest}/preview",
        "/assets/{digest}/original",
    ] {
        permissions
            .register(
                Method::GET,
                format!("{prefix}{ROUTER_PREFIX}{suffix}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                    .or(has_scope("engineering:read")?)
                    .or(has_scope("engineering:write")?),
            )
            .await?;
    }
    for suffix in [
        "/assets/{digest}/browse",
        "/comparisons",
        "/goose/source-plans",
    ] {
        permissions
            .register(
                Method::POST,
                format!("{prefix}{ROUTER_PREFIX}{suffix}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                    .or(has_scope("engineering:read")?)
                    .or(has_scope("engineering:write")?),
            )
            .await?;
    }
    permissions
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/assets/{{digest}}/mapping"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:write")?),
        )
        .await?;
    permissions
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/snapshots"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:write")?),
        )
        .await?;
    permissions
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/documents"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:write")?),
        )
        .await?;
    permissions
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/nsd"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:write")?),
        )
        .await?;
    permissions
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/assets"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:write")?),
        )
        .await?;
    permissions
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/assets/{{digest}}/publication-preview"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_scope("engineering:write")?)
                .or(has_scope("engineering:publish")?),
        )
        .await?;
    permissions
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/assets/{{digest}}/publish"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:publish")?),
        )
        .await?;
    Ok(())
}

/// Report real validator/store readiness before the browser uploads a document.
async fn status(state: web::Data<Arc<AppState>>) -> WebResult<HttpResponse> {
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(state.gateway.engineering().status())))
}

/// Two explicit persisted sources produce an admitted read-only diagnostic page.
async fn compare(
    payload: web::Payload,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let (request, _admission) =
        engineering_json::<ComparisonRequest>(payload, &state, 128 * 1024).await?;
    let page = state
        .gateway
        .engineering()
        .compare(request)
        .await
        .map_err(WebError::from)?;
    let body = page
        .encode_json(&WebResponse::ok(&page.page))
        .map_err(WebError::from)?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .content_type("application/json")
        .body(page.into_body(body).map_err(WebError::from)?))
}

/// Read-only preflight exposes complete types and open authority gates from actual assets.
async fn goose_source_plan(
    payload: web::Payload,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let (request, _admission) =
        engineering_json::<SourceRequest>(payload, &state, 32 * 1024).await?;
    let page = state
        .gateway
        .engineering()
        .plan_goose_source(request)
        .await
        .map_err(WebError::from)?;
    let body = page
        .encode_json(&WebResponse::ok(&page.page))
        .map_err(WebError::from)?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .content_type("application/json")
        .body(page.into_body(body).map_err(WebError::from)?))
}

/// A live capture accepts a scope selection, never caller-supplied observed JSON.
async fn capture(
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
    payload: web::Payload,
) -> WebResult<HttpResponse> {
    let deadline = Instant::now() + Duration::from_millis(state.engineering_upload_timeout_ms);
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let (request, _admission) =
        engineering_json::<CaptureRequest>(payload, &state, 128 * 1024).await?;
    let info = state
        .gateway
        .engineering()
        .capture_mms(request, principal, deadline.into_std())
        .await
        .map_err(WebError::from)?;
    Ok(HttpResponse::Created()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(info)))
}

/// Consume exactly one named file, with count and byte admission before allocation.
async fn import(
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
    multipart: Multipart,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let deadline = Instant::now() + Duration::from_millis(state.engineering_upload_timeout_ms);
    let upload = Arc::clone(&state.engineering_uploads)
        .try_acquire_owned()
        .map_err(|_| WebError::TooManyRequests)?;
    let service = state.gateway.engineering();
    if !service.status().scl_import_available {
        return Err(WebError::ServiceUnavailable);
    }
    let bytes = read_file(multipart, deadline, state.engineering_max_input_bytes).await?;
    let info = timeout_at(deadline, service.import_scl(bytes, principal))
        .await
        .map_err(|_| WebError::RequestTimeout)?
        .map_err(WebError::from)?;
    drop(upload);
    Ok(HttpResponse::Created()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(info)))
}

/// Typed source identity never carries a filename or path traversal component.
#[derive(Deserialize)]
struct AssetPath {
    /// Canonical lowercase SHA-256 identity.
    digest: AssetDigest,
}

/// Page size is validated again by the owning service.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewPage {
    /// Zero-based offset into the complete server graph.
    #[serde(default)]
    offset: usize,
    /// Explicit bounded item count.
    limit: Option<usize>,
}

/// Return declaration evidence without allocating an unbounded complete graph DTO.
async fn preview(
    path: web::Path<AssetPath>,
    query: web::Query<PreviewPage>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let service = state.gateway.engineering();
    let page = service
        .preview(
            path.digest,
            query.offset,
            query
                .limit
                .unwrap_or_else(|| service.status().max_page_nodes.min(16)),
        )
        .await
        .map_err(WebError::from)?;
    let body = page
        .encode_json(&WebResponse::ok(&page.page))
        .map_err(WebError::from)?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .body(page.into_body(body).map_err(WebError::from)?))
}

/// Download original bytes; their backing owner retains the output byte reservation.
async fn original(
    path: web::Path<AssetPath>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let original = state
        .gateway
        .engineering()
        .original(path.digest)
        .await
        .map_err(WebError::from)?;
    let (content_type, suffix) = match original.source {
        AssetSource::Document {} => ("application/octet-stream", "bin"),
        AssetSource::Scl { .. } => ("application/xml", "xml"),
        AssetSource::Nsd { identity, .. } => (
            "application/xml",
            match identity.role() {
                ng_gateway_sdk::engineering::NsdRole::Data => "nsd",
                ng_gateway_sdk::engineering::NsdRole::Service => "snsd",
                ng_gateway_sdk::engineering::NsdRole::Applicability => "appns",
            },
        ),
        AssetSource::Mms { .. } => ("application/json", "json"),
    };
    Ok(HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, content_type))
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header((
            header::HeaderName::from_static("x-content-type-options"),
            "nosniff",
        ))
        .insert_header((
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}.{suffix}\"", path.digest),
        ))
        .body(original.bytes))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NsdImport {
    role: ng_gateway_sdk::engineering::NsdRole,
}

/// Explicit role selects a schema root; all identity facts still come from verified original bytes.
async fn import_nsd(
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
    request: web::Query<NsdImport>,
    multipart: Multipart,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let deadline = Instant::now() + Duration::from_millis(state.engineering_upload_timeout_ms);
    let upload = Arc::clone(&state.engineering_uploads)
        .try_acquire_owned()
        .map_err(|_| WebError::TooManyRequests)?;
    let service = state.gateway.engineering();
    if !service.status().nsd_import_available {
        return Err(WebError::ServiceUnavailable);
    }
    let bytes = read_file(multipart, deadline, state.engineering_max_input_bytes).await?;
    let info = timeout_at(deadline, service.import_nsd(request.role, bytes, principal))
        .await
        .map_err(|_| WebError::RequestTimeout)?
        .map_err(WebError::from)?;
    drop(upload);
    Ok(HttpResponse::Created()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(info)))
}

async fn import_document(
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
    multipart: Multipart,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let deadline = Instant::now() + Duration::from_millis(state.engineering_upload_timeout_ms);
    let upload = Arc::clone(&state.engineering_uploads)
        .try_acquire_owned()
        .map_err(|_| WebError::TooManyRequests)?;
    let service = state.gateway.engineering();
    if !service.status().document_import_available {
        return Err(WebError::ServiceUnavailable);
    }
    let bytes = read_file(multipart, deadline, state.engineering_max_input_bytes).await?;
    let info = timeout_at(deadline, service.import_document(bytes, principal))
        .await
        .map_err(|_| WebError::RequestTimeout)?
        .map_err(WebError::from)?;
    drop(upload);
    Ok(HttpResponse::Created()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(info)))
}

/// Metadata lookup does not reinterpret an opaque supporting asset as an XML model.
async fn asset_info(
    path: web::Path<AssetPath>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let info = state
        .gateway
        .engineering()
        .asset_info(path.digest)
        .await
        .map_err(WebError::from)?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(info)))
}

/// Only provenance for the current desired revision can be shown as an active contract.
async fn current_contract(
    path: web::Path<i32>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let page = state
        .gateway
        .engineering_publication()
        .current_contract(path.into_inner())
        .await
        .map_err(WebError::from)?;
    let body = page
        .encode_json(&WebResponse::ok(&page.page))
        .map_err(WebError::from)?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .content_type("application/json")
        .body(page.into_body(body).map_err(WebError::from)?))
}

/// Admit one exact file field with cumulative bytes and one absolute upload deadline.
async fn read_file(
    mut multipart: Multipart,
    deadline: Instant,
    maximum: usize,
) -> WebResult<Vec<u8>> {
    let mut field = timeout_at(deadline, multipart.next())
        .await
        .map_err(|_| WebError::RequestTimeout)?
        .ok_or_else(|| WebError::BadRequest("one file field is required".into()))?
        .map_err(|error| WebError::BadRequest(format!("invalid multipart field: {error}")))?;
    if field.name() != Some("file") {
        return Err(WebError::BadRequest(
            "upload field must be named file".into(),
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = timeout_at(deadline, field.next())
        .await
        .map_err(|_| WebError::RequestTimeout)?
    {
        let chunk = chunk
            .map_err(|error| WebError::BadRequest(format!("invalid upload bytes: {error}")))?;
        let size = bytes
            .len()
            .checked_add(chunk.len())
            .filter(|size| *size <= maximum)
            .ok_or(WebError::PayloadTooLarge)?;
        bytes
            .try_reserve(size - bytes.len())
            .map_err(|_| WebError::TooManyRequests)?;
        bytes.extend_from_slice(&chunk);
    }
    drop(field);
    if timeout_at(deadline, multipart.next())
        .await
        .map_err(|_| WebError::RequestTimeout)?
        .is_some()
    {
        return Err(WebError::BadRequest(
            "exactly one file field is accepted".into(),
        ));
    }
    Ok(bytes)
}

/// POST carries a typed read-only path; it does not publish configuration or connect.
async fn browse(
    path: web::Path<AssetPath>,
    request: web::Json<BrowseRequest>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let page = state
        .gateway
        .engineering()
        .browse(path.digest, request.into_inner())
        .await
        .map_err(WebError::from)?;
    let body = page
        .encode_json(&WebResponse::ok(&page.page))
        .map_err(WebError::from)?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .body(page.into_body(body).map_err(WebError::from)?))
}

/// Complete proposal compilation is authorized as engineering preparation, without activation.
async fn mapping(
    path: web::Path<AssetPath>,
    payload: web::Payload,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let (request, _admission) = engineering_json::<MappingRequest>(
        payload,
        &state,
        state.gateway.engineering().status().max_mapping_bytes,
    )
    .await?;
    let page = state
        .gateway
        .engineering()
        .compile_mapping(path.digest, request)
        .await
        .map_err(WebError::from)?;
    let body = page
        .encode_json(&WebResponse::ok(&page.page))
        .map_err(WebError::from)?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .body(page.into_body(body).map_err(WebError::from)?))
}

/// Admit count and bytes before reading or decoding a complete proposal.
async fn engineering_json<T: DeserializeOwned>(
    mut payload: web::Payload,
    state: &Arc<AppState>,
    limit: usize,
) -> WebResult<(T, OwnedSemaphorePermit)> {
    let admission = Arc::clone(&state.engineering_uploads)
        .try_acquire_owned()
        .map_err(|_| WebError::TooManyRequests)?;
    let deadline = Instant::now() + Duration::from_millis(state.engineering_upload_timeout_ms);
    let mut bytes = Vec::new();
    while let Some(chunk) = timeout_at(deadline, payload.next())
        .await
        .map_err(|_| WebError::RequestTimeout)?
    {
        let chunk = chunk.map_err(|error| {
            WebError::BadRequest(format!("invalid engineering request bytes: {error}"))
        })?;
        let size = bytes
            .len()
            .checked_add(chunk.len())
            .filter(|size| *size <= limit)
            .ok_or(WebError::PayloadTooLarge)?;
        bytes
            .try_reserve(size - bytes.len())
            .map_err(|_| WebError::TooManyRequests)?;
        bytes.extend_from_slice(&chunk);
    }
    let request = serde_json::from_slice(&bytes)
        .map_err(|error| WebError::BadRequest(format!("invalid engineering proposal: {error}")))?;
    Ok((request, admission))
}

/// Every preview binds the complete source, desired topology and loaded driver identity.
async fn publication_preview(
    path: web::Path<AssetPath>,
    payload: web::Payload,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let (request, _admission) = engineering_json::<PublicationRequest>(
        payload,
        &state,
        state.gateway.engineering().status().max_mapping_bytes,
    )
    .await?;
    let page = state
        .gateway
        .engineering_publication()
        .preview(path.digest, request)
        .await
        .map_err(WebError::from)?;
    let body = page
        .encode_json(&WebResponse::ok(&page.page))
        .map_err(WebError::from)?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .body(page.into_body(body).map_err(WebError::from)?))
}

/// A receipt acknowledges committed desired state and carries the actual activation outcome.
async fn publish(
    path: web::Path<AssetPath>,
    context: RequestContext,
    payload: web::Payload,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let (request, _admission) = engineering_json::<PublishRequest>(
        payload,
        &state,
        state.gateway.engineering().status().max_mapping_bytes,
    )
    .await?;
    let receipt = state
        .gateway
        .engineering_publication()
        .publish(path.digest, request, principal)
        .await
        .map_err(WebError::from)?;
    Ok(HttpResponse::Accepted()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(receipt)))
}
