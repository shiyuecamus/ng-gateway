//! System branding management API endpoints (SYSTEM_ADMIN only).
//!
//! Branding is a **global** configuration and affects all users (including unauthenticated pages).
//! This module provides authenticated endpoints for updating:
//! - title
//! - logo
//! - favicon
//!
//! Public read endpoints are implemented separately in `crate::api::public`.

use crate::{
    extractors::ValidatedJson,
    ingress::{
        input_error,
        owner::{Direction, Origin},
        BodyBacking, RequestArrival,
    },
    middleware::RequestContext,
    rbac::has_any_role,
    response::{error::WebError, handler, WebResponse, WebResult},
};
use actix_multipart::Multipart;
use actix_web::{http::Method, web};
use futures_util::StreamExt;
use ng_gateway_domain::{
    domain::branding::UpdateBrandingTitle,
    error::{rbac::RBACError, storage::StorageError, StorageResult},
    lifecycle::ApplicationReadiness,
    ports::branding::BrandingWriter,
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::{admission::ByteLease, allocation::Shared};
use std::{future::poll_fn, io::ErrorKind as StdErrorKind, sync::Arc, task::Poll};
use tracing::{info, instrument};
use web::{Data, ServiceConfig};

pub(super) const ROUTER_PREFIX: &str = "/branding";

/// Maximum allowed logo size in bytes.
///
/// This limit is enforced server-side as the final safety line.
const MAX_LOGO_BYTES: usize = 10 * 1024 * 1024;

/// Maximum allowed favicon size in bytes.
const MAX_FAVICON_BYTES: usize = 256 * 1024;

/// Share the installed writer and the process admission that authorizes its use.
pub(crate) struct BrandingWrites {
    writer: Arc<dyn BrandingWriter>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl BrandingWrites {
    pub(crate) fn new(
        writer: Arc<dyn BrandingWriter>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self { writer, readiness }
    }

    fn writer(&self) -> StorageResult<&dyn BrandingWriter> {
        if self.readiness.is_ready() {
            Ok(self.writer.as_ref())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }
}

/// Configure branding management routes.
pub(crate) fn configure_routes(cfg: &mut ServiceConfig) {
    cfg.route(
        "/title",
        web::put().to(handler::RetainedHandler(update_title)),
    )
    .route(
        "/logo",
        web::post().to(handler::RetainedHandler(upload_logo)),
    )
    .route(
        "/favicon",
        web::post().to(handler::RetainedHandler(upload_favicon)),
    );
}

/// Initialize RBAC rules for branding module.
#[instrument(name = "init-branding-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
    payload: ValidatedJson<UpdateBrandingTitle>,
    arrival: RequestArrival,
    branding: Data<BrandingWrites>,
) -> RequestInput<WebResult<WebResponse<()>>> {
    arrival
        .run_input(payload.into_inner(), move |payload, context| async move {
            branding
                .writer()?
                .update_title(payload.title, context.storage_credit())
                .await?;
            Ok(WebResponse::<()>::ok_empty())
        })
        .await
}

async fn upload_logo(
    _ctx: RequestContext,
    mut multipart: Multipart,
    arrival: RequestArrival,
    branding: Data<BrandingWrites>,
) -> WebResult<RequestInput<WebResult<WebResponse<()>>>> {
    let input =
        read_single_file_multipart(&mut multipart, MAX_LOGO_BYTES, AssetKind::Logo, &arrival)
            .await?;
    Ok(arrival
        .run_input(input, move |upload, context| async move {
            branding
                .writer()?
                .update_logo(upload.mime, upload.bytes, context.storage_credit())
                .await?;
            Ok(WebResponse::<()>::ok_empty())
        })
        .await)
}

async fn upload_favicon(
    _ctx: RequestContext,
    mut multipart: Multipart,
    arrival: RequestArrival,
    branding: Data<BrandingWrites>,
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
            branding
                .writer()?
                .update_favicon(upload.mime, upload.bytes, context.storage_credit())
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
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut owned = String::new();
        owned
            .try_reserve_exact(mime.len())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if owned.capacity() != mime.len() {
            return Err(StdErrorKind::OutOfMemory.into());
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
#[path = "../../../../tests/unit/api/boot/branding_upload.rs"]
mod tests;
