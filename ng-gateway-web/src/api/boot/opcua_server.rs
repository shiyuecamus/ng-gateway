//! OPC UA Server northward app HTTP endpoints.
//!
//! # Layering
//! This module is intentionally **OPC UA protocol-agnostic** beyond the
//! capability id and the inspector DTO it consumes. All wire-format
//! derivations (NodeId, BrowsePath, AccessLevel, type names, discovery URLs)
//! are produced by the `opcua-server` plugin and reach this module pre-rendered
//! through `OpcuaServerRuntimeSnapshot::materialized`. The web layer is a
//! pure renderer — its only job is to:
//!
//! 1. Authorize the request via RBAC.
//! 2. Resolve `AppInfo` + `PluginInfo` for overview metadata.
//! 3. Invoke the shared registered observation authority with the original
//!    principal, arrival time and installed application identity.
//! 4. Render the snapshot into a deterministic XLSX workbook in a blocking
//!    pool to avoid stalling actix workers.

use super::{
    app::{receiver as app_receiver, ROUTER_PREFIX as APP_ROUTER_PREFIX},
    plugin::receiver as plugin_receiver,
};
use crate::{
    capability::{certificate::Owned, ObservationBody},
    extractors::ValidatedPath,
    ingress::RequestArrival,
    middleware::RequestContext,
};
use crate::{
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_web::{
    http::{
        header::{
            self, Charset, ContentDisposition, DispositionParam, DispositionType, ExtendedValue,
        },
        Method, StatusCode,
    },
    web, HttpRequest, HttpResponse, Responder,
};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    domain::{
        app::AppInfo,
        capability::{CapabilityResult, CapabilityTarget, Observation, ObservationResponse},
        common::PathId,
        plugin::PluginInfo,
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::{input::RequestInput, WebResponse},
    Gateway, PermChecker,
};
use ng_gateway_repository::{app::AppRepository, plugin::PluginRepository};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::northward::opcua_server::{
    MaterializedNode, OpcuaServerCertSummary, OpcuaServerRuntimeSnapshot, PublicCertificate,
    CAPABILITY_INSPECTOR_BOOT, CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
};
use rust_xlsxwriter::{Format, Workbook, Worksheet};
use serde::Serialize;
use std::sync::Arc;
use tracing::{info, instrument};

mod export;

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/opcua_server/export.rs"]
mod export_tests;

/// Plugin type identifier this endpoint accepts.
const OPCUA_SERVER_PLUGIN_TYPE: &str = "opcua-server";

/// XLSX MIME for OOXML spreadsheets (RFC 4839 / OOXML §3).
const XLSX_CONTENT_TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

/// Stable header layout for the Points sheet.
///
/// Layout & ordering are part of the public export contract; do not reorder
/// without bumping the export schema version (separate from `inspector:vN`).
const POINT_HEADERS: [&str; 20] = [
    "#",
    "Channel Name",
    "Device Name",
    "Point Key",
    "Point Name",
    "Description",
    "Type",
    "NodeId",
    "Browse Path",
    "Wire DataType",
    "OPC UA DataType",
    "Logical DataType",
    "AccessMode",
    "OPC UA AccessLevel",
    "Unit",
    "Min Value",
    "Max Value",
    "Transform Scale",
    "Transform Offset",
    "Transform Negate",
];

/// Stable label rows for the Overview sheet.
///
/// Layout & ordering are part of the public export contract; do not reorder
/// without bumping the export schema version (separate from `inspector:vN`).
const OVERVIEW_FIELDS: [&str; 17] = [
    "App Name",
    "Plugin Type",
    "Plugin Version",
    "Namespace URI",
    "Application URI",
    "Product URI",
    "Bind Address",
    "Advertised Endpoints",
    "Certificate Thumbprint",
    "Certificate CN",
    "Certificate SAN URI",
    "Certificate SAN Hostnames",
    "Certificate SAN IPs",
    "Certificate Not Before",
    "Certificate Not After",
    "Certificate Health",
    "Total Materialized Points",
];

/// Configure OPC UA Server app routes.
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        "/{id}/opcua-server/export-points.xlsx",
        web::get().to(export_points),
    )
    .route(
        "/{id}/opcua-server/certificate",
        web::get().to(public_certificate_info),
    )
    .route(
        "/{id}/opcua-server/certificate.der",
        web::get().to(download_public_certificate),
    );
}

/// Initialize RBAC rules for OPC UA Server app export APIs.
#[inline]
#[instrument(name = "init-opcua-server-app-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    let rules = ["export-points.xlsx", "certificate", "certificate.der"]
        .into_iter()
        .map(|suffix| {
            Ok((
                Method::GET,
                format!("{router_prefix}{APP_ROUTER_PREFIX}/{{id}}/opcua-server/{suffix}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                    .or(has_resource_operation(EntityType::App, Operation::Read)?)
                    .or(has_scope("northward-app:read")?),
            ))
        })
        .collect::<WebResult<Vec<_>, RBACError>>()?;

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("OPC UA Server app RBAC rules initialized successfully");
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PublicCertificateInfo<'a> {
    sha256_hex: &'a str,
    summary: &'a OpcuaServerCertSummary,
}

async fn public_certificate_info(
    params: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    context: RequestContext,
    arrival: RequestArrival,
    request: HttpRequest,
) -> WebResult<HttpResponse> {
    let loaded = load_public_certificate(
        params.id,
        Arc::clone(&state.gateway),
        Observation {
            principal: context.principal.ok_or(WebError::Unauthorized)?,
            received_at: context.received_at,
        },
        arrival.fixed(())?,
    )
    .await?;
    let certificate = match loaded {
        CertificateLoad::Certificate(certificate) => certificate,
        CertificateLoad::AppFailure(error) => {
            return Ok(error.map(Err::<WebResponse<()>, _>).respond_to(&request))
        }
    };
    let _verified_der = certificate.der().map_err(WebError::from)?;
    let publication = Arc::clone(certificate.publication());
    publication.verify().await.map_err(WebError::from)?;
    let value = certificate.as_ref();
    let reply = publication
        .context()
        .respond(&WebResponse::ok(PublicCertificateInfo {
            sha256_hex: &value.sha256_hex,
            summary: &value.summary,
        }))
        .map_err(|error| WebError::from(ng_gateway_error::NGError::from(error)))?;
    let result = ObservationResponse::new(reply, publication).map_err(WebError::from)?;
    ObservationBody::from(result)
        .into_response(HttpResponse::Ok().insert_header((header::CACHE_CONTROL, "no-store")))
}

async fn download_public_certificate(
    params: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    context: RequestContext,
    arrival: RequestArrival,
    request: HttpRequest,
) -> WebResult<HttpResponse> {
    let loaded = load_public_certificate(
        params.id,
        Arc::clone(&state.gateway),
        Observation {
            principal: context.principal.ok_or(WebError::Unauthorized)?,
            received_at: context.received_at,
        },
        arrival.fixed(())?,
    )
    .await?;
    let certificate = match loaded {
        CertificateLoad::Certificate(certificate) => certificate,
        CertificateLoad::AppFailure(error) => {
            return Ok(error.map(Err::<WebResponse<()>, _>).respond_to(&request))
        }
    };
    certificate
        .publication()
        .verify()
        .await
        .map_err(WebError::from)?;
    let der = certificate.der().map_err(WebError::from)?;
    ObservationBody::from(der).into_response(
        HttpResponse::Ok()
            .insert_header((header::CONTENT_TYPE, "application/pkix-cert"))
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .insert_header((
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ))
            .insert_header((
                header::HeaderName::from_static("x-certificate-sha256"),
                certificate.as_ref().sha256_hex.as_str(),
            ))
            .insert_header(build_content_disposition(format!(
                "ng-gateway-opcua-server-{}.der",
                params.id
            ))),
    )
}

/// Certificate publication and received AppInfo failures keep their distinct owners.
pub(super) enum CertificateLoad {
    /// Existing verified certificate/publication owner, independent from AppInfo.
    Certificate(Owned<PublicCertificate>),
    /// Persisted app metadata or type-check failure retains its original input receipt.
    AppFailure(RequestInput<WebError>),
}
impl CertificateLoad {
    /// Check only the original certificate app type after complete persisted decoding.
    pub(super) fn check_app(app: RequestInput<AppInfo>) -> RequestInput<WebResult<()>> {
        if app.plugin_type == OPCUA_SERVER_PLUGIN_TYPE {
            return app.map(|_| Ok(()));
        }
        let message = "App is not an OPC UA Server";
        if let Err(error) = app.reserve(message.len()) {
            return app.map(|_| Err(crate::ingress::input_error(error)));
        }
        app.map(|_| Err(WebError::BadRequest(message.to_owned())))
    }
}

/// Validate full persisted AppInfo before entering the original certificate capability path.
async fn load_public_certificate(
    app_id: i32,
    gateway: Arc<dyn Gateway>,
    observation: Observation,
    input: RequestInput<()>,
) -> WebResult<CertificateLoad> {
    let selected = match AppRepository::detail(app_id, input.storage_credit()).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            return Ok(CertificateLoad::AppFailure(
                input.map(|()| WebError::NotFound(EntityType::App.to_string())),
            ))
        }
        Err(error) => {
            return Ok(CertificateLoad::AppFailure(
                input.map(|()| app_receiver::failure(error)),
            ))
        }
    };
    let app = match app_receiver::receive_metadata(selected, input).transpose() {
        Ok(value) => value,
        Err(error) => return Ok(CertificateLoad::AppFailure(error)),
    };
    let checked = match CertificateLoad::check_app(app).transpose() {
        Ok(value) => value,
        Err(error) => return Ok(CertificateLoad::AppFailure(error)),
    };
    // No AppInfo field is used after this check. Certificate success and failure
    // continue through their existing capability/publication ownership boundary.
    drop(checked);
    let raw = observe(
        gateway,
        app_id,
        CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
        observation,
    )
    .await?;
    Owned::<PublicCertificate>::decode(raw)
        .await
        .map(CertificateLoad::Certificate)
        .map_err(WebError::from)
}

/// Three moved, admitted metadata fields consumed by the export worker.
pub(super) struct ExportMetadata {
    /// Original app name backing.
    pub(super) app_name: String,
    /// Original plugin type backing.
    pub(super) plugin_type: String,
    /// Original plugin version backing.
    pub(super) plugin_version: String,
}
impl ExportMetadata {
    /// Preserve the original app-type check before the PluginInfo query.
    pub(super) fn check_app(app: RequestInput<AppInfo>) -> RequestInput<WebResult<String>> {
        if app.plugin_type == OPCUA_SERVER_PLUGIN_TYPE {
            return app.map(|app| Ok(app.name));
        }
        const PREFIX: &str = "plugin type '";
        const SUFFIX: &str = "' does not support OPC UA Server point export";
        let Some(bytes) = PREFIX
            .len()
            .checked_add(app.plugin_type.len())
            .and_then(|n| n.checked_add(SUFFIX.len()))
        else {
            return app.map(|_| Err(WebError::TooManyRequests));
        };
        if let Err(error) = app.reserve(bytes) {
            return app.map(|_| Err(crate::ingress::input_error(error)));
        }
        let mut message = String::new();
        if message.try_reserve_exact(bytes).is_err() || message.capacity() != bytes {
            return app.map(|_| Err(WebError::TooManyRequests));
        }
        message.push_str(PREFIX);
        message.push_str(&app.plugin_type);
        message.push_str(SUFFIX);
        app.map(|_| Err(WebError::BadRequest(message)))
    }
    /// Move only already admitted fields, rejecting unrelated arrival or data receipts.
    pub(super) fn receive(
        app_name: RequestInput<String>,
        plugin: RequestInput<PluginInfo>,
    ) -> RequestInput<WebResult<Self>> {
        if !Shared::ptr_eq(app_name.origin(), plugin.origin())
            || !Shared::ptr_eq(app_name.storage_credit(), plugin.storage_credit())
        {
            return app_name.map(|_| Err(WebError::ServiceUnavailable));
        }
        app_name.map(|app_name| {
            let parts = plugin.into_parts();
            Ok(Self {
                app_name,
                plugin_type: parts.value.plugin_type,
                plugin_version: parts.value.version,
            })
        })
    }
}

#[instrument(name = "export-opcua-server-points", skip_all, fields(app_id = params.id))]
async fn export_points(
    params: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    context: RequestContext,
    arrival: RequestArrival,
    request: HttpRequest,
    service: web::Data<crate::api::boot::import::transport::Service>,
) -> WebResult<HttpResponse> {
    let observation = Observation {
        principal: context.principal.ok_or(WebError::Unauthorized)?,
        received_at: context.received_at,
    };
    let input = arrival.fixed(())?;
    let selected = match AppRepository::detail(params.id, input.storage_credit()).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            return Ok(input
                .map(|()| {
                    Err::<WebResponse<()>, _>(WebError::NotFound(EntityType::App.to_string()))
                })
                .respond_to(&request))
        }
        Err(error) => {
            return Ok(input
                .map(|()| Err::<WebResponse<()>, _>(app_receiver::failure(error)))
                .respond_to(&request))
        }
    };
    let app = match app_receiver::receive_metadata(selected, input).transpose() {
        Ok(value) => value,
        Err(error) => return Ok(error.map(Err::<WebResponse<()>, _>).respond_to(&request)),
    };
    let plugin_id = app.plugin_id;
    let app_name = match ExportMetadata::check_app(app).transpose() {
        Ok(value) => value,
        Err(error) => return Ok(error.map(Err::<WebResponse<()>, _>).respond_to(&request)),
    };
    let receiving = app_name.context();
    let selected = match PluginRepository::detail(plugin_id, receiving.storage_credit()).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            return Ok(receiving
                .map(|()| {
                    Err::<WebResponse<()>, _>(WebError::NotFound(EntityType::Plugin.to_string()))
                })
                .respond_to(&request))
        }
        Err(error) => {
            return Ok(receiving
                .map(|()| Err::<WebResponse<()>, _>(plugin_receiver::failure(error)))
                .respond_to(&request))
        }
    };
    let plugin = match plugin_receiver::receive_info(selected, receiving).transpose() {
        Ok(value) => value,
        Err(error) => return Ok(error.map(Err::<WebResponse<()>, _>).respond_to(&request)),
    };
    let metadata = match ExportMetadata::receive(app_name, plugin).transpose() {
        Ok(value) => value,
        Err(error) => return Ok(error.map(Err::<WebResponse<()>, _>).respond_to(&request)),
    };
    let raw = observe(
        Arc::clone(&state.gateway),
        params.id,
        CAPABILITY_INSPECTOR_BOOT,
        observation,
    )
    .await?;
    raw.publication().verify().await.map_err(WebError::from)?;
    let publication = Arc::clone(raw.publication());
    if metadata.app_name.len() > service.policy().limits.max_cell_bytes {
        return Err(export::limit("metadata cell bytes"));
    }
    let filename_bytes = metadata
        .app_name
        .len()
        .checked_add(64)
        .and_then(|n| n.checked_mul(3))
        .ok_or(WebError::TooManyRequests)?;
    metadata
        .reserve(filename_bytes)
        .map_err(crate::ingress::input_error)?;
    let content_disposition = build_content_disposition(make_download_filename(&metadata.app_name));
    let input = metadata.map(|metadata| (metadata, raw));
    let bytes = service
        .export_workbook(&arrival, input, |(metadata, raw), policy, check| {
            let mut check = || {
                check().map_err(crate::api::boot::import::transport::parse_error)?;
                raw.publication().check().map_err(WebError::from)
            };
            let snapshot = export::decode(raw.as_ref(), policy, &mut check)?;
            render_received_export(metadata, &snapshot, policy, &mut check)
        })
        .await
        .transpose()
        .map_err(|error| error.into_parts().value)?;
    publication.verify().await.map_err(WebError::from)?;
    ObservationBody::from_workbook(bytes, publication)?.into_response(
        HttpResponse::build(StatusCode::OK)
            .insert_header((header::CONTENT_TYPE, XLSX_CONTENT_TYPE))
            .insert_header((header::CONTENT_ENCODING, "identity"))
            .insert_header((header::CACHE_CONTROL, "no-store, no-transform"))
            .insert_header((
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ))
            .insert_header(content_disposition),
    )
}

/// Build the real business workbook from borrowed metadata and a bounded native snapshot.
pub(super) fn render_received_export(
    metadata: &ExportMetadata,
    snapshot: &OpcuaServerRuntimeSnapshot,
    policy: &ng_gateway_models::settings::TemplateImport,
    check: &mut dyn FnMut() -> WebResult<()>,
) -> WebResult<Workbook> {
    export::check_cells(metadata, snapshot, policy, check)?;
    build_workbook(metadata, snapshot, check)
}

/// Invoke only through the original host principal, arrival time and captured app revision.
async fn observe(
    gateway: Arc<dyn Gateway>,
    app_id: i32,
    id: &str,
    observation: Observation,
) -> WebResult<CapabilityResult> {
    let authority = gateway.capabilities();
    let inventory = authority
        .inventory(CapabilityTarget::App(app_id), observation.clone())
        .await
        .map_err(WebError::from)?;
    let revision = inventory.configuration_revision;
    drop(inventory);
    let invocation = authority
        .admit(
            CapabilityTarget::App(app_id),
            id.into(),
            revision.to_string().parse().map_err(WebError::from)?,
            observation,
        )
        .await
        .map_err(WebError::from)?;
    invocation
        .execute(bytes::Bytes::from_static(b"null"))
        .await
        .map_err(WebError::from)
}

fn build_content_disposition(filename: String) -> ContentDisposition {
    ContentDisposition {
        disposition: DispositionType::Attachment,
        parameters: vec![
            DispositionParam::Filename(filename.clone()),
            DispositionParam::FilenameExt(ExtendedValue {
                charset: Charset::Ext("UTF-8".to_string()),
                language_tag: None,
                value: filename.into_bytes(),
            }),
        ],
    }
}

/// Build a safe ASCII-only download filename from the app display name.
///
/// Non-ASCII characters are replaced **per scalar value** (not per byte) so
/// CJK app names degrade to single dashes per glyph. The fallback `app` name
/// guarantees we never emit `opcua-server-points-.xlsx`.
fn make_download_filename(app_name: &str) -> String {
    let mut safe = String::with_capacity(app_name.len());
    for ch in app_name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            safe.push(ch);
        } else {
            safe.push('-');
        }
    }
    if safe.is_empty() {
        safe.push_str("app");
    }
    format!("opcua-server-points-{safe}.xlsx")
}

/// Construct the two canonical sheets; the shared service owns final bounded encoding.
fn build_workbook(
    metadata: &ExportMetadata,
    snapshot: &OpcuaServerRuntimeSnapshot,
    check: &mut dyn FnMut() -> WebResult<()>,
) -> WebResult<Workbook> {
    let mut workbook = Workbook::new();
    let header_format = Format::new().set_bold();
    let node_id_format = Format::new().set_font_name("Consolas").set_bold();

    {
        let worksheet = workbook.add_worksheet();
        worksheet.set_name("Overview").map_err(export::xlsx_error)?;
        write_overview_sheet(worksheet, metadata, snapshot, &header_format)?;
    }

    {
        let worksheet = workbook.add_worksheet();
        worksheet.set_name("Points").map_err(export::xlsx_error)?;
        write_points_sheet(
            worksheet,
            &snapshot.materialized,
            &header_format,
            &node_id_format,
            check,
        )?;
    }

    Ok(workbook)
}

fn write_overview_sheet(
    worksheet: &mut Worksheet,
    metadata: &ExportMetadata,
    snapshot: &OpcuaServerRuntimeSnapshot,
    header_format: &Format,
) -> WebResult<()> {
    worksheet
        .write_with_format(0, 0, "Field", header_format)
        .map_err(export::xlsx_error)?;
    worksheet
        .write_with_format(0, 1, "Value", header_format)
        .map_err(export::xlsx_error)?;

    let advertised_endpoints = snapshot.advertised_endpoints.join("\n");
    let total_points = snapshot.materialized.len();

    // String-valued rows (positions 1..=8) — Field 9..=15 may also be strings
    // when the certificate summary is present, otherwise we render a single
    // "PKI not ready" placeholder.
    let mut row: u32 = 1;
    let write_kv = |worksheet: &mut Worksheet,
                    label_idx: usize,
                    value: &str,
                    row_ref: &mut u32|
     -> WebResult<()> {
        worksheet
            .write(*row_ref, 0, OVERVIEW_FIELDS[label_idx])
            .map_err(export::xlsx_error)?;
        worksheet
            .write(*row_ref, 1, value)
            .map_err(export::xlsx_error)?;
        *row_ref += 1;
        Ok(())
    };

    write_kv(worksheet, 0, metadata.app_name.as_str(), &mut row)?;
    write_kv(worksheet, 1, metadata.plugin_type.as_str(), &mut row)?;
    write_kv(worksheet, 2, metadata.plugin_version.as_str(), &mut row)?;
    write_kv(worksheet, 3, snapshot.namespace_uri.as_str(), &mut row)?;
    write_kv(worksheet, 4, snapshot.application_uri.as_str(), &mut row)?;
    write_kv(worksheet, 5, snapshot.product_uri.as_str(), &mut row)?;
    write_kv(worksheet, 6, snapshot.bind_addr.as_str(), &mut row)?;
    write_kv(worksheet, 7, advertised_endpoints.as_str(), &mut row)?;

    if let Some(cert) = snapshot.cert_summary.as_ref() {
        let san_hosts = cert.san_hostnames.join("\n");
        let san_ips = cert.san_ips.join("\n");
        let not_before = cert.not_before.to_rfc3339();
        let not_after = cert.not_after.to_rfc3339();
        let health = format!("{} ({} days to expiry)", cert.health, cert.days_to_expiry);
        write_kv(worksheet, 8, cert.thumbprint_hex.as_str(), &mut row)?;
        write_kv(worksheet, 9, cert.common_name.as_str(), &mut row)?;
        write_kv(worksheet, 10, cert.san_uri.as_str(), &mut row)?;
        write_kv(worksheet, 11, san_hosts.as_str(), &mut row)?;
        write_kv(worksheet, 12, san_ips.as_str(), &mut row)?;
        write_kv(worksheet, 13, not_before.as_str(), &mut row)?;
        write_kv(worksheet, 14, not_after.as_str(), &mut row)?;
        write_kv(worksheet, 15, health.as_str(), &mut row)?;
    } else {
        const PLACEHOLDER: &str = "(PKI not ready)";
        for idx in 8..=15 {
            write_kv(worksheet, idx, PLACEHOLDER, &mut row)?;
        }
    }

    // The total-points row is the only one carrying a numeric value, so we
    // write it without going through the string helper.
    worksheet
        .write(row, 0, OVERVIEW_FIELDS[16])
        .map_err(export::xlsx_error)?;
    worksheet
        .write(row, 1, total_points as u32)
        .map_err(export::xlsx_error)?;

    worksheet
        .set_freeze_panes(1, 0)
        .map_err(export::xlsx_error)?;
    worksheet.autofit();
    Ok(())
}

fn write_points_sheet(
    worksheet: &mut Worksheet,
    rows: &[MaterializedNode],
    header_format: &Format,
    node_id_format: &Format,
    check: &mut dyn FnMut() -> WebResult<()>,
) -> WebResult<()> {
    for (col, header) in POINT_HEADERS.iter().enumerate() {
        worksheet
            .write_with_format(0, col as u16, *header, header_format)
            .map_err(export::xlsx_error)?;
    }

    for (idx, row) in rows.iter().enumerate() {
        check()?;
        let excel_row = (idx + 1) as u32;
        let seq = (idx + 1) as u32;
        worksheet
            .write(excel_row, 0, seq)
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 1, row.channel_name.as_str())
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 2, row.device_name.as_str())
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 3, row.point_key.as_str())
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 4, row.point_name.as_str())
            .map_err(export::xlsx_error)?;
        if let Some(description) = row.description.as_ref() {
            worksheet
                .write(excel_row, 5, description.as_str())
                .map_err(export::xlsx_error)?;
        }
        worksheet
            .write(excel_row, 6, row.point_type.as_str())
            .map_err(export::xlsx_error)?;
        worksheet
            .write_with_format(excel_row, 7, row.node_id.as_str(), node_id_format)
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 8, row.browse_path.as_str())
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 9, row.wire_data_type.as_str())
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 10, row.opcua_data_type.as_str())
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 11, row.logical_data_type.as_str())
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 12, row.access_mode.as_str())
            .map_err(export::xlsx_error)?;
        worksheet
            .write(excel_row, 13, row.opcua_access_level.as_str())
            .map_err(export::xlsx_error)?;
        if let Some(unit) = row.unit.as_ref() {
            worksheet
                .write(excel_row, 14, unit.as_str())
                .map_err(export::xlsx_error)?;
        }
        if let Some(min_value) = row.min_value {
            worksheet
                .write(excel_row, 15, min_value)
                .map_err(export::xlsx_error)?;
        }
        if let Some(max_value) = row.max_value {
            worksheet
                .write(excel_row, 16, max_value)
                .map_err(export::xlsx_error)?;
        }
        if let Some(scale) = row.transform_scale {
            worksheet
                .write(excel_row, 17, scale)
                .map_err(export::xlsx_error)?;
        }
        if let Some(offset) = row.transform_offset {
            worksheet
                .write(excel_row, 18, offset)
                .map_err(export::xlsx_error)?;
        }
        worksheet
            .write(excel_row, 19, row.transform_negate)
            .map_err(export::xlsx_error)?;
    }

    let last_row = rows.len() as u32;
    worksheet
        .autofilter(0, 0, last_row, (POINT_HEADERS.len() - 1) as u16)
        .map_err(export::xlsx_error)?;
    worksheet
        .set_freeze_panes(1, 0)
        .map_err(export::xlsx_error)?;
    worksheet.autofit();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{open_workbook_from_rs, Data, Reader, Xlsx};
    use ng_gateway_models::domain::opcua_server::OpcuaServerExportContext;
    use std::io::Cursor;

    fn render_workbook(context: &OpcuaServerExportContext) -> WebResult<Vec<u8>> {
        let metadata = ExportMetadata {
            app_name: context.app_name.clone(),
            plugin_type: context.plugin_type.clone(),
            plugin_version: context.plugin_version.clone(),
        };
        render_received_export(
            &metadata,
            &context.snapshot,
            &Default::default(),
            &mut || Ok(()),
        )?
        .save_to_buffer()
        .map_err(export::xlsx_error)
    }

    pub(super) fn make_context(materialized: Vec<MaterializedNode>) -> OpcuaServerExportContext {
        OpcuaServerExportContext {
            app_name: "demo".to_string(),
            plugin_type: "opcua-server".to_string(),
            plugin_version: "0.0.0-boot".to_string(),
            snapshot: OpcuaServerRuntimeSnapshot {
                namespace_index: 1,
                namespace_uri: "urn:test:namespace".to_string(),
                application_uri: "urn:test:app".to_string(),
                product_uri: "urn:test:product".to_string(),
                bind_addr: "0.0.0.0:4840".to_string(),
                advertised_endpoints: vec!["opc.tcp://gateway.local:4840/".to_string()],
                cert_summary: None,
                materialized,
            },
        }
    }

    pub(super) fn sample_node(seq: u32) -> MaterializedNode {
        MaterializedNode {
            point_id: seq as i32,
            channel_name: "channel-a".to_string(),
            device_name: "device-1".to_string(),
            point_key: format!("temp{seq}"),
            point_name: format!("Temperature {seq}"),
            description: Some("ambient".to_string()),
            point_type: "telemetry".to_string(),
            access_mode: "read".to_string(),
            wire_data_type: "float32".to_string(),
            logical_data_type: "float32".to_string(),
            node_id: format!("ns=1;s=channel-a/device-1/temp{seq}"),
            browse_path: format!("/Objects/NG-Gateway/channel-a/device-1/temp{seq}"),
            opcua_data_type: "Float".to_string(),
            opcua_access_level: "CurrentRead".to_string(),
            unit: Some("℃".to_string()),
            min_value: Some(-40.0),
            max_value: Some(120.0),
            transform_scale: Some(1.0),
            transform_offset: Some(0.0),
            transform_negate: false,
        }
    }

    fn open(bytes: Vec<u8>) -> Xlsx<Cursor<Vec<u8>>> {
        open_workbook_from_rs(Cursor::new(bytes)).expect("workbook should be parseable")
    }

    #[test]
    fn emits_overview_and_points_sheets() {
        let ctx = make_context(vec![sample_node(1), sample_node(2)]);
        let bytes = render_workbook(&ctx).expect("workbook render must succeed");
        let workbook = open(bytes);
        assert_eq!(
            workbook.sheet_names(),
            vec!["Overview".to_string(), "Points".to_string()]
        );
    }

    #[test]
    fn overview_sheet_emits_full_canonical_field_layout() {
        let ctx = make_context(vec![sample_node(1)]);
        let bytes = render_workbook(&ctx).unwrap();
        let mut wb = open(bytes);
        let range = wb
            .worksheet_range("Overview")
            .expect("Overview sheet must exist");

        assert_eq!(range.get_value((0, 0)), Some(&Data::String("Field".into())));
        assert_eq!(range.get_value((0, 1)), Some(&Data::String("Value".into())));
        for (offset, field) in OVERVIEW_FIELDS.iter().enumerate() {
            let row = (offset + 1) as u32;
            assert_eq!(
                range.get_value((row, 0)),
                Some(&Data::String((*field).to_string())),
                "field row {row} mismatch (field = {field})"
            );
        }
    }

    #[test]
    fn overview_sheet_renders_pki_placeholder_when_summary_absent() {
        let ctx = make_context(vec![sample_node(1)]);
        let bytes = render_workbook(&ctx).unwrap();
        let mut wb = open(bytes);
        let range = wb.worksheet_range("Overview").unwrap();

        // Bind Address / Advertised Endpoints follow the static identity rows.
        assert_eq!(
            range.get_value((7, 1)),
            Some(&Data::String("0.0.0.0:4840".to_string()))
        );
        assert!(range
            .get_value((8, 1))
            .map(|v| matches!(v, Data::String(s) if s.contains("opc.tcp://gateway.local:4840/")))
            .unwrap_or(false));

        // The 8 cert rows must all carry the placeholder when summary is None.
        for row in 9..=16 {
            assert_eq!(
                range.get_value((row, 1)),
                Some(&Data::String("(PKI not ready)".to_string())),
                "row {row} must carry placeholder"
            );
        }
    }

    #[test]
    fn overview_sheet_renders_cert_summary_when_present() {
        use chrono::TimeZone;
        let mut ctx = make_context(vec![sample_node(1)]);
        ctx.snapshot.cert_summary = Some(
            ng_gateway_sdk::northward::opcua_server::OpcuaServerCertSummary {
                thumbprint_hex: "abcdef0123".to_string(),
                common_name: "NG-Gateway OPC UA Server".to_string(),
                san_uri: "urn:ng:opcua-server".to_string(),
                san_hostnames: vec!["gateway.local".to_string()],
                san_ips: vec!["192.168.1.10".to_string()],
                not_before: chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
                not_after: chrono::Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap(),
                days_to_expiry: 240,
                health: "healthy".to_string(),
            },
        );
        let bytes = render_workbook(&ctx).unwrap();
        let mut wb = open(bytes);
        let range = wb.worksheet_range("Overview").unwrap();

        // thumbprint row (offset 9)
        assert_eq!(
            range.get_value((9, 1)),
            Some(&Data::String("abcdef0123".to_string()))
        );
        // health row (offset 16)
        assert!(range
            .get_value((16, 1))
            .map(|v| matches!(v, Data::String(s) if s.contains("healthy")))
            .unwrap_or(false));
    }

    #[test]
    fn points_sheet_uses_stable_header_layout() {
        let ctx = make_context(vec![sample_node(1)]);
        let bytes = render_workbook(&ctx).unwrap();
        let mut wb = open(bytes);
        let range = wb.worksheet_range("Points").unwrap();
        for (col, header) in POINT_HEADERS.iter().enumerate() {
            assert_eq!(
                range.get_value((0, col as u32)),
                Some(&Data::String((*header).to_string())),
                "header column {col} mismatch"
            );
        }
        assert_eq!(
            range.get_value((1, 7)),
            Some(&Data::String("ns=1;s=channel-a/device-1/temp1".to_string())),
        );
    }

    #[test]
    fn empty_materialized_yields_workbook_with_only_headers() {
        let ctx = make_context(Vec::new());
        let bytes = render_workbook(&ctx).unwrap();
        let mut wb = open(bytes);
        let range = wb.worksheet_range("Points").unwrap();
        assert_eq!(range.height(), 1);
        assert_eq!(range.width(), POINT_HEADERS.len());
    }

    #[test]
    fn make_download_filename_handles_unsafe_chars() {
        assert_eq!(
            make_download_filename("hello"),
            "opcua-server-points-hello.xlsx"
        );
        assert_eq!(
            make_download_filename("App / Demo"),
            "opcua-server-points-App---Demo.xlsx"
        );
        assert_eq!(make_download_filename(""), "opcua-server-points-app.xlsx");
        assert_eq!(
            make_download_filename("北向应"),
            "opcua-server-points----.xlsx",
            "non-ASCII collapses per scalar value"
        );
    }
}
