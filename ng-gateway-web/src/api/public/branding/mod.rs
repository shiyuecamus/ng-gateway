//! Public branding endpoints (no authentication required).
//!
//! These endpoints are designed for:
//! - Login page rendering (before authentication)
//! - Browser favicon fetching
//! - Frontend bootstrap (runtime title/logo/favicon)
//!
//! # Routes
//! - GET `/branding.json`
//! - GET `/branding/logo`
//! - GET `/branding/favicon.ico`
//! - GET `/favicon.ico` (compat alias)

use crate::{
    ingress,
    response::{
        error::{self, WebError},
        WebResult,
    },
    BrandingReads, UiService,
};
use actix_web::{
    http::header::{self, HeaderValue},
    middleware::{self, Compress},
    web, HttpRequest, HttpResponse,
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::branding::BrandingPublicConfig,
    ports::branding::{BrandingAssetKind, BrandingAssetView, BrandingMetadataView},
};
use ng_gateway_runtime::admission::output::{Buffer, Output};
use std::io::{Result as StdResult, Write};
use web::{Data, ServiceConfig};

/// Default URLs returned by `/branding.json`.
const BRANDING_LOGO_URL: &str = "/branding/logo";
const BRANDING_FAVICON_URL: &str = "/branding/favicon.ico";

/// Configure public branding routes.
pub fn configure_public_branding_routes(cfg: &mut ServiceConfig) {
    cfg.service(
        web::resource("/branding.json")
            .wrap(middleware::from_fn(ingress::bind_output))
            .wrap(Compress::default())
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(web::get().to(get_branding_json)),
    )
    .service(
        web::resource(BRANDING_LOGO_URL)
            .wrap(middleware::from_fn(ingress::bind_output))
            .wrap(Compress::default())
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(web::get().to(get_branding_logo)),
    )
    .service(
        web::resource(BRANDING_FAVICON_URL)
            .wrap(middleware::from_fn(ingress::bind_output))
            .wrap(Compress::default())
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(web::get().to(get_branding_favicon)),
    )
    // The browser favicon endpoint is explicitly used by current index.html.
    .service(
        web::resource("/favicon.ico")
            .wrap(middleware::from_fn(ingress::bind_output))
            .wrap(Compress::default())
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(web::get().to(get_branding_favicon)),
    );
}

async fn get_branding_json(branding: Data<BrandingReads>) -> WebResult<HttpResponse> {
    let mut result = None;
    branding
        .repository()?
        .metadata(&mut |view| result = Some(metadata_response(view)))
        .await?;
    selected_response(result)
}

fn metadata_response(view: BrandingMetadataView<'_>) -> WebResult<HttpResponse> {
    let body = BrandingPublicConfig {
        title: view.title,
        logo_url: BRANDING_LOGO_URL,
        favicon_url: BRANDING_FAVICON_URL,
        updated_at: view.updated_at,
    };
    let owner = Output::current()?;
    error::json_response(
        owner,
        HttpResponse::Ok().insert_header((header::CACHE_CONTROL, "no-cache")),
        &body,
    )
    .map_err(WebError::from)
}

async fn get_branding_logo(
    req: HttpRequest,
    branding: Data<BrandingReads>,
) -> WebResult<HttpResponse> {
    serve_asset(
        &req,
        &branding,
        BrandingAssetKind::Logo,
        "public, max-age=3600",
    )
    .await
}

async fn get_branding_favicon(
    req: HttpRequest,
    branding: Data<BrandingReads>,
) -> WebResult<HttpResponse> {
    serve_asset(&req, &branding, BrandingAssetKind::Favicon, "no-cache").await
}

async fn serve_asset(
    req: &HttpRequest,
    branding: &BrandingReads,
    kind: BrandingAssetKind,
    cache_control: &'static str,
) -> WebResult<HttpResponse> {
    let mut result = None;
    branding
        .repository()?
        .asset(kind, &mut |view| {
            if view.bytes == kind.installation_placeholder() {
                if let Some(response) = req
                    .app_data::<Data<UiService>>()
                    .and_then(|ui| ui.default_branding(req, kind))
                {
                    result = Some(Ok(response));
                    return;
                }
            }
            result = Some(asset_response(req, view, cache_control))
        })
        .await?;
    selected_response(result)
}

fn selected_response(result: Option<WebResult<HttpResponse>>) -> WebResult<HttpResponse> {
    result.unwrap_or_else(|| {
        Err(WebError::InternalError(
            "Branding is not initialized".to_string(),
        ))
    })
}

/// The query row remains live through admission/copy; final Bytes owns output storage.
fn asset_response(
    req: &HttpRequest,
    asset: BrandingAssetView<'_>,
    cache_control: &'static str,
) -> WebResult<HttpResponse> {
    let data = asset.bytes;
    let mime = asset.mime;
    let etag = build_weak_etag(asset.updated_at, data.len());
    if is_etag_match(req, &etag) {
        return Ok(HttpResponse::NotModified()
            .insert_header((header::ETAG, etag))
            .finish());
    }
    let response = (|| -> StdResult<HttpResponse> {
        let owner = Output::current()?;
        owner.check_output()?;
        let bytes = if data.is_empty() {
            Bytes::new()
        } else {
            let mut buffer = Buffer::new(owner.clone())?;
            buffer.write_all(data)?;
            Bytes::from_owner(buffer)
        };
        owner.check_output()?;
        let mut response = HttpResponse::Ok()
            .insert_header((header::CONTENT_TYPE, mime))
            .insert_header((header::CACHE_CONTROL, cache_control))
            .insert_header((header::ETAG, etag))
            .body(bytes);
        response.head_mut().output_owner = Some(owner);
        Ok(response)
    })();
    Ok(response.unwrap_or_else(error::output_failure))
}

fn build_weak_etag(updated_at: Option<DateTime<Utc>>, len: usize) -> HeaderValue {
    let ts = updated_at.map(|t| t.timestamp_millis()).unwrap_or(0);
    // Weak ETag is sufficient for immutable binary replacement.
    let value = format!("W/\"{}-{}\"", ts, len);
    value
        .parse::<HeaderValue>()
        .unwrap_or(HeaderValue::from_static("W/\"0-0\""))
}

fn is_etag_match(req: &HttpRequest, etag: &HeaderValue) -> bool {
    req.headers()
        .get(header::IF_NONE_MATCH)
        .is_some_and(|v| v == etag)
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/public/branding.rs"]
mod tests;
