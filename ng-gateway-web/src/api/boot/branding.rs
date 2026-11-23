//! System branding management API endpoints (SYSTEM_ADMIN only).
//!
//! Branding is a **global** configuration and affects all users (including unauthenticated pages).
//! This module provides authenticated endpoints for updating:
//! - title
//! - logo
//! - favicon
//!
//! Public read endpoints are implemented separately in `crate::api::public`.

use crate::ingress::{
    input_error,
    owner::{Direction, Origin},
    BodyBacking, RequestArrival,
};
use crate::{middleware::RequestContext, rbac::has_any_role};
use actix_multipart::Multipart;
use actix_web::{http::Method, web};
use futures_util::StreamExt;
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{
    domain::branding::UpdateBrandingTitle, rbac::PermRule, rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::WebResponse, PermChecker,
};
use ng_gateway_repository::{branding::BrandingRepository, get_db_connection};
use ng_gateway_runtime::admission::ByteLease;
use std::{future::poll_fn, io, task::Poll};
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/branding";

/// Maximum allowed logo size in bytes.
///
/// This limit is enforced server-side as the final safety line.
const MAX_LOGO_BYTES: usize = 10 * 1024 * 1024;

/// Maximum allowed favicon size in bytes.
const MAX_FAVICON_BYTES: usize = 256 * 1024;

/// Configure branding management routes.
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/title", web::put().to(update_title))
        .route("/logo", web::post().to(upload_logo))
        .route("/favicon", web::post().to(upload_favicon));
}

/// Initialize RBAC rules for branding module.
#[inline]
#[instrument(name = "init-branding-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing branding module RBAC rules...");

    let rules: [(Method, String, Box<dyn PermRule>); 3] = [
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/title"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/logo"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/favicon"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Branding module RBAC rules initialized successfully");
    Ok(())
}

async fn update_title(
    _ctx: RequestContext,
    payload: crate::extractors::ValidatedJson<UpdateBrandingTitle>,
    arrival: RequestArrival,
) -> RequestInput<WebResult<WebResponse<()>>> {
    arrival
        .run_input(payload.into_inner(), move |payload, context| async move {
            let db = get_db_connection().await?;
            BrandingRepository::update_title(&db, payload.title, context.storage_credit()).await?;
            Ok(WebResponse::<()>::ok_empty())
        })
        .await
}

async fn upload_logo(
    _ctx: RequestContext,
    mut multipart: Multipart,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<()>>>> {
    let input =
        read_single_file_multipart(&mut multipart, MAX_LOGO_BYTES, AssetKind::Logo, &arrival)
            .await?;
    Ok(arrival
        .run_input(input, move |upload, context| async move {
            let db = get_db_connection().await?;
            BrandingRepository::update_logo(
                &db,
                upload.mime,
                upload.bytes,
                context.storage_credit(),
            )
            .await?;
            Ok(WebResponse::<()>::ok_empty())
        })
        .await)
}

async fn upload_favicon(
    _ctx: RequestContext,
    mut multipart: Multipart,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<()>>>> {
    let input = read_single_file_multipart(
        &mut multipart,
        MAX_FAVICON_BYTES,
        AssetKind::Favicon,
        &arrival,
    )
    .await?;
    Ok(arrival
        .run_input(input, move |upload, context| async move {
            let db = get_db_connection().await?;
            BrandingRepository::update_favicon(
                &db,
                upload.mime,
                upload.bytes,
                context.storage_credit(),
            )
            .await?;
            Ok(WebResponse::<()>::ok_empty())
        })
        .await)
}

/// The existing request receipt follows both owned fields into accepted work.
struct Upload {
    mime: String,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
enum AssetKind {
    Logo,
    Favicon,
}

impl AssetKind {
    #[inline]
    fn allowed_mimes(&self) -> &'static [&'static str] {
        match self {
            AssetKind::Logo => &["image/png", "image/webp", "image/jpeg"],
            AssetKind::Favicon => &["image/x-icon", "image/vnd.microsoft.icon", "image/png"],
        }
    }
}

/// Read the original first field into admitted data, preserving its size/MIME contract.
///
/// # Errors
/// - Returns 400 when no file is provided, MIME is not allowed, or size exceeds the limit.
async fn read_single_file_multipart(
    multipart: &mut Multipart,
    max_bytes: usize,
    kind: AssetKind,
    arrival: &RequestArrival,
) -> WebResult<RequestInput<Upload>> {
    // This owner observes an already bound input deadline, if any, and Web stop.
    // Multipart does not acquire a new timeout or inherit the JSON policy here.
    let reading = Origin::output(&arrival.origin, Direction::Input).map_err(input_error)?;
    let mut field = poll_fn(|context| {
        if let Err(error) = reading.poll_output(context) {
            return Poll::Ready(Err(input_error(error)));
        }
        let next = multipart.poll_next_unpin(context);
        if next.is_ready() {
            if let Err(error) = reading.check_output() {
                return Poll::Ready(Err(input_error(error)));
            }
        }
        next.map(Ok)
    })
    .await?
    .ok_or_else(|| WebError::BadRequest("No file uploaded".to_string()))??;

    // AsRef and Display expose the same full MIME text, including parameters.
    let mime: &str = field.content_type().map(AsRef::as_ref).unwrap_or_default();

    if mime.is_empty() || !kind.allowed_mimes().contains(&mime) {
        return Err(WebError::BadRequest(format!(
            "Invalid content-type: `{}` (allowed: {:?})",
            if mime.is_empty() { "<empty>" } else { mime },
            kind.allowed_mimes()
        )));
    }

    reading.check_output().map_err(input_error)?;
    let original = arrival.business.allocation_budget();
    let mime_input = RequestInput::new(arrival.business.clone(), || {
        let credit = original
            .reserve(mime.len())
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let mut owned = String::new();
        owned
            .try_reserve_exact(mime.len())
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if owned.capacity() != mime.len() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        owned.push_str(mime);
        Ok((owned, credit))
    })
    .map_err(input_error)?;

    let mut backing = BodyBacking::new(original, max_bytes);
    let mut total: usize = 0;
    while let Some(chunk) = poll_fn(|context| {
        if let Err(error) = reading.poll_output(context) {
            return Poll::Ready(Err(input_error(error)));
        }
        let next = field.poll_next_unpin(context);
        if next.is_ready() {
            if let Err(error) = reading.check_output() {
                return Poll::Ready(Err(input_error(error)));
            }
        }
        next.map(Ok)
    })
    .await?
    {
        let data = chunk?;
        total = total.saturating_add(data.len());
        if total > max_bytes {
            return Err(WebError::BadRequest(format!(
                "File too large: {} bytes (max {})",
                total, max_bytes
            )));
        }
        backing.extend(&data).map_err(input_error)?;
    }

    if backing.as_ref().is_empty() {
        return Err(WebError::BadRequest("Empty file uploaded".to_string()));
    }

    reading.check_output().map_err(input_error)?;
    let (bytes, mut file_credit): (Vec<u8>, ByteLease) = backing.into();
    if let Err(error) = mime_input.storage_credit().merge(&mut file_credit) {
        // The file must physically retire before its untransferred receipt.
        drop(bytes);
        return Err(input_error(error));
    }
    let input = mime_input.map(|mime| Upload { mime, bytes });
    input.check().map_err(input_error)?;
    Ok(input)
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/branding_upload.rs"]
mod tests;
