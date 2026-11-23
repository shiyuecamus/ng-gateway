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

use actix_web::{
    http::header::{self, HeaderValue},
    web, HttpRequest, HttpResponse,
};
use bytes::Bytes;
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::domain::branding::BrandingPublicConfig;
use ng_gateway_repository::{
    branding::{BrandingAsset, BrandingAssetKind, BrandingRepository},
    get_db_connection,
};
use ng_gateway_runtime::admission::output::{Buffer, Output};
use sea_orm::prelude::DateTimeUtc;
use std::io::{self, Write};

/// Default URLs returned by `/branding.json`.
const BRANDING_LOGO_URL: &str = "/branding/logo";
const BRANDING_FAVICON_URL: &str = "/branding/favicon.ico";

/// Configure public branding routes.
pub fn configure_public_branding_routes(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::resource("/branding.json")
            .wrap(actix_web::middleware::from_fn(crate::ingress::bind_output))
            .wrap(actix_web::middleware::Compress::default())
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .route(web::get().to(get_branding_json)),
    )
    .service(
        web::resource(BRANDING_LOGO_URL)
            .wrap(actix_web::middleware::from_fn(crate::ingress::bind_output))
            .wrap(actix_web::middleware::Compress::default())
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .route(web::get().to(get_branding_logo)),
    )
    .service(
        web::resource(BRANDING_FAVICON_URL)
            .wrap(actix_web::middleware::from_fn(crate::ingress::bind_output))
            .wrap(actix_web::middleware::Compress::default())
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .route(web::get().to(get_branding_favicon)),
    )
    // The browser favicon endpoint is explicitly used by current index.html.
    .service(
        web::resource("/favicon.ico")
            .wrap(actix_web::middleware::from_fn(crate::ingress::bind_output))
            .wrap(actix_web::middleware::Compress::default())
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .route(web::get().to(get_branding_favicon)),
    );
}

async fn get_branding_json(_req: HttpRequest) -> WebResult<HttpResponse> {
    let db = get_db_connection().await?;
    let branding = BrandingRepository::metadata(&db)
        .await?
        .ok_or(WebError::InternalError(
            "Branding is not initialized".to_string(),
        ))?;
    let body = BrandingPublicConfig {
        title: branding.title()?,
        logo_url: BRANDING_LOGO_URL,
        favicon_url: BRANDING_FAVICON_URL,
        updated_at: branding.updated_at()?,
    };
    let owner = Output::current()?;
    ng_gateway_error::web::json_response(
        owner,
        HttpResponse::Ok().insert_header((header::CACHE_CONTROL, "no-cache")),
        &body,
    )
    .map_err(WebError::from)
}

async fn get_branding_logo(req: HttpRequest) -> WebResult<HttpResponse> {
    let db = get_db_connection().await?;
    let asset = BrandingRepository::asset(&db, BrandingAssetKind::Logo)
        .await?
        .ok_or(WebError::InternalError(
            "Branding is not initialized".to_string(),
        ))?;
    asset_response(&req, &asset, "public, max-age=3600")
}

async fn get_branding_favicon(req: HttpRequest) -> WebResult<HttpResponse> {
    let db = get_db_connection().await?;
    let asset = BrandingRepository::asset(&db, BrandingAssetKind::Favicon)
        .await?
        .ok_or(WebError::InternalError(
            "Branding is not initialized".to_string(),
        ))?;
    asset_response(&req, &asset, "no-cache")
}

/// The query row remains live through admission/copy; final Bytes owns output storage.
fn asset_response(
    req: &HttpRequest,
    asset: &BrandingAsset,
    cache_control: &'static str,
) -> WebResult<HttpResponse> {
    let data = asset.bytes()?;
    let mime = asset.mime()?;
    let etag = build_weak_etag(asset.updated_at()?, data.len());
    if is_etag_match(req, &etag) {
        return Ok(HttpResponse::NotModified()
            .insert_header((header::ETAG, etag))
            .finish());
    }
    let response = (|| -> io::Result<HttpResponse> {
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
    Ok(response.unwrap_or_else(ng_gateway_error::web::output_failure))
}

#[inline]
fn build_weak_etag(updated_at: Option<DateTimeUtc>, len: usize) -> HeaderValue {
    let ts = updated_at.map(|t| t.timestamp_millis()).unwrap_or(0);
    // Weak ETag is sufficient for immutable binary replacement.
    let value = format!("W/\"{}-{}\"", ts, len);
    value
        .parse::<HeaderValue>()
        .unwrap_or(HeaderValue::from_static("W/\"0-0\""))
}

#[inline]
fn is_etag_match(req: &HttpRequest, etag: &HeaderValue) -> bool {
    req.headers()
        .get(header::IF_NONE_MATCH)
        .is_some_and(|v| v == etag)
}

#[cfg(test)]
#[path = "../../../tests/unit/api/public/branding.rs"]
mod tests;
