//! Authorized offline IEC engineering; ingestion does not connect or activate a driver.

mod asset_projection;
mod browse_projection;
mod compare_projection;
mod publication_projection;

use self::{
    asset_projection::{AssetInfoBody, AssetPreviewBody},
    browse_projection::BrowseBody,
    compare_projection::ComparisonBody,
    publication_projection::{
        MappingBody, PublicationPreviewBody, PublicationReceiptBody, PublicationRecordBody,
    },
};
use super::channel::connection_settings;
use crate::{
    ingress::{ApiJsonLimits, EngineeringJson, RequestJson},
    middleware::RequestContext,
    rbac::{has_any_role, has_scope},
    response::{engineering::EngineeringResponse, error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_multipart::Multipart;
use actix_web::{
    http::{header, Method, StatusCode},
    web, CustomizeResponder, HttpResponse, Responder,
};
use futures_util::StreamExt;
use ng_gateway_contracts::management::engineering::{
    browse::location::{BrowseLocation, BrowseRequest},
    comparison::ComparisonRequest,
    publication::{
        mapping::{goose, mms},
        request as publication,
    },
    request::{AssetPath, AssetPreviewQuery, AssetUploadRequest, CaptureRequest},
};
use ng_gateway_domain::{
    domain::{
        configuration::ConfigurationRevision,
        engineering::{
            AssetSelection, AssetSource, BrowseLocation as NativeLocation,
            BrowseRequest as BrowseCommand, CaptureRequest as CaptureCommand,
            ComparisonRequest as CompareCommand, ComparisonStatus, MappingRequest, NodeComponent,
            PointMapping, ReportMapping,
        },
        engineering_goose::{SourcePlan, SourceRequest},
        engineering_goose_publication,
        engineering_publication::{
            PublicationAcquisition, PublicationChannel, PublicationRequest, PublicationTarget,
            PublishRequest,
        },
    },
    enums::common::{ReportType, Status},
    error::rbac::RBACError,
    ports::engineering::Engineering,
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_sdk::engineering::{declarations::IedContract, AssetDigest};
use serde::Deserialize;
use std::sync::Arc;
use tokio::time::{timeout_at, Duration, Instant};

/// Single boot route namespace for immutable IEC engineering sources.
pub(super) const ROUTER_PREFIX: &str = "/engineering/iec61850";

/// Register upload, bounded preview and original-source retrieval.
pub(crate) fn configure_routes(configuration: &mut web::ServiceConfig, limits: ApiJsonLimits) {
    configuration
        .app_data(limits.engineering_small)
        .route("/status", web::get().to(status))
        .route("/assets", web::post().to(import))
        .route("/documents", web::post().to(import_document))
        .route("/nsd", web::post().to(import_nsd))
        .route("/assets/{digest}", web::get().to(asset_info))
        .route(
            "/channels/{channel_id}/contract",
            web::get().to(current_contract),
        )
        .service(
            web::resource("/snapshots")
                .app_data(limits.engineering_selection)
                .route(web::post().to(crate::response::handler::RetainedHandler(capture))),
        )
        .service(
            web::resource("/comparisons")
                .app_data(limits.engineering_selection)
                .route(web::post().to(crate::response::handler::RetainedHandler(compare))),
        )
        .route(
            "/goose/source-plans",
            web::post().to(crate::response::handler::RetainedHandler(goose_source_plan)),
        )
        .route("/assets/{digest}/preview", web::get().to(preview))
        .route(
            "/assets/{digest}/browse",
            web::post().to(crate::response::handler::RetainedHandler(browse)),
        )
        .service(
            web::resource("/assets/{digest}/mapping")
                .app_data(limits.engineering_mapping)
                .route(web::post().to(crate::response::handler::RetainedHandler(mapping))),
        )
        .route("/assets/{digest}/original", web::get().to(original));
    configuration
        .service(
            web::resource("/assets/{digest}/publication-preview")
                .app_data(limits.engineering_mapping)
                .route(web::post().to(crate::response::handler::RetainedHandler(
                    publication_preview,
                ))),
        )
        .service(
            web::resource("/assets/{digest}/publish")
                .app_data(limits.engineering_mapping)
                .route(web::post().to(crate::response::handler::RetainedHandler(publish))),
        );
}

/// Imports and reads require explicit management scope or the administrator role.
pub(crate) async fn init_rbac_rules(
    prefix: &str,
    permissions: &dyn PermChecker,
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
async fn status(state: web::Data<ManagementServices>) -> WebResult<HttpResponse> {
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(state.engineering.status())))
}

type CompareInput = ComparisonRequest<AssetDigest, ComparisonStatus>;

/// Compare two explicit persisted sources under the request's original admission.
async fn compare(
    input: EngineeringJson<CompareInput>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<EngineeringResponse<ComparisonBody>>> {
    let EngineeringJson {
        value: request,
        admission: _admission,
    } = input;
    let request = request.map(|request| CompareCommand {
        declaration: AssetSelection {
            digest: request.declaration.digest,
            server: request.declaration.server,
        },
        observation: AssetSelection {
            digest: request.observation.digest,
            server: request.observation.server,
        },
        domains: request.domains,
        statuses: request.statuses,
        offset: request.offset,
        limit: request.limit,
    });
    state.engineering.compare(request).await.map(|result| {
        result
            .map(|output| EngineeringResponse(output.map(ComparisonBody)))
            .map_err(WebError::from)
    })
}

/// Read-only preflight exposes complete types and open authority gates from actual assets.
async fn goose_source_plan(
    input: EngineeringJson<SourceRequest>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<EngineeringResponse<SourcePlan>>> {
    let EngineeringJson {
        value: request,
        admission: _admission,
    } = input;
    state
        .engineering
        .plan_goose_source(request)
        .await
        .map(|result| result.map(EngineeringResponse).map_err(WebError::from))
}

/// A live capture accepts a scope selection, never caller-supplied observed JSON.
async fn capture(
    context: RequestContext,
    state: web::Data<ManagementServices>,
    input: EngineeringJson<CaptureRequest<ConfigurationRevision>>,
) -> RequestInput<WebResult<CustomizeResponder<WebResponse<AssetInfoBody>>>> {
    let EngineeringJson {
        value: request,
        admission: _admission,
    } = input;
    let deadline = match context
        .received_at
        .checked_add(Duration::from_millis(state.engineering_upload_timeout_ms))
    {
        Some(deadline) => deadline,
        None => return request.map(|_| Err(WebError::RequestTimeout)),
    };
    let principal = match context.principal {
        Some(principal) => principal,
        None => return request.map(|_| Err(WebError::Unauthorized)),
    };
    let request = request.map(|input| CaptureCommand {
        channel_id: input.channel_id,
        configuration_revision: input.configuration_revision,
        domains: input.domains,
    });
    state
        .engineering
        .capture_mms(request, principal, deadline)
        .await
        .map(|result| {
            result
                .map(|info| {
                    WebResponse::ok(AssetInfoBody(info))
                        .customize()
                        .with_status(StatusCode::CREATED)
                        .insert_header((header::CACHE_CONTROL, "no-store"))
                })
                .map_err(WebError::from)
        })
}

/// Consume exactly one named file, with count and byte admission before allocation.
async fn import(
    context: RequestContext,
    state: web::Data<ManagementServices>,
    multipart: Multipart,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let deadline = Instant::now() + Duration::from_millis(state.engineering_upload_timeout_ms);
    let upload = Arc::clone(&state.engineering_uploads)
        .try_acquire_owned()
        .map_err(|_| WebError::TooManyRequests)?;
    let service = state.engineering.as_ref();
    let status = service.status();
    if !status.scl_import_available {
        return Err(WebError::ServiceUnavailable);
    }
    let input = read_file(multipart, deadline, status.max_input_bytes, service).await?;
    let info = timeout_at(deadline, service.import_scl(input.file, principal))
        .await
        .map_err(|_| WebError::RequestTimeout)?
        .map_err(WebError::from)?;
    drop(upload);
    Ok(HttpResponse::Created()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(AssetInfoBody(info))))
}

/// Return declaration evidence without allocating an unbounded complete graph DTO.
async fn preview(
    path: web::Path<AssetPath<AssetDigest>>,
    query: web::Query<AssetPreviewQuery>,
    state: web::Data<ManagementServices>,
) -> WebResult<EngineeringResponse<AssetPreviewBody>> {
    let service = state.engineering.as_ref();
    service
        .preview(
            path.digest,
            query.offset,
            query
                .limit
                .unwrap_or_else(|| service.status().max_page_nodes.min(16)),
        )
        .await
        .map(|output| EngineeringResponse(output.map(AssetPreviewBody)))
        .map_err(WebError::from)
}

/// Download original bytes; their backing owner retains the output byte reservation.
async fn original(
    path: web::Path<AssetPath<AssetDigest>>,
    state: web::Data<ManagementServices>,
) -> WebResult<HttpResponse> {
    let original = state
        .engineering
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
    state: web::Data<ManagementServices>,
    request: web::Query<NsdImport>,
    multipart: Multipart,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let deadline = Instant::now() + Duration::from_millis(state.engineering_upload_timeout_ms);
    let upload = Arc::clone(&state.engineering_uploads)
        .try_acquire_owned()
        .map_err(|_| WebError::TooManyRequests)?;
    let service = state.engineering.as_ref();
    let status = service.status();
    if !status.nsd_import_available {
        return Err(WebError::ServiceUnavailable);
    }
    let input = read_file(multipart, deadline, status.max_input_bytes, service).await?;
    let info = timeout_at(
        deadline,
        service.import_nsd(request.role, input.file, principal),
    )
    .await
    .map_err(|_| WebError::RequestTimeout)?
    .map_err(WebError::from)?;
    drop(upload);
    Ok(HttpResponse::Created()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(AssetInfoBody(info))))
}

async fn import_document(
    context: RequestContext,
    state: web::Data<ManagementServices>,
    multipart: Multipart,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let deadline = Instant::now() + Duration::from_millis(state.engineering_upload_timeout_ms);
    let upload = Arc::clone(&state.engineering_uploads)
        .try_acquire_owned()
        .map_err(|_| WebError::TooManyRequests)?;
    let service = state.engineering.as_ref();
    let status = service.status();
    if !status.document_import_available {
        return Err(WebError::ServiceUnavailable);
    }
    let input = read_file(multipart, deadline, status.max_input_bytes, service).await?;
    let info = timeout_at(deadline, service.import_document(input.file, principal))
        .await
        .map_err(|_| WebError::RequestTimeout)?
        .map_err(WebError::from)?;
    drop(upload);
    Ok(HttpResponse::Created()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(AssetInfoBody(info))))
}

/// Metadata lookup does not reinterpret an opaque supporting asset as an XML model.
async fn asset_info(
    path: web::Path<AssetPath<AssetDigest>>,
    state: web::Data<ManagementServices>,
) -> WebResult<HttpResponse> {
    let info = state
        .engineering
        .asset_info(path.digest)
        .await
        .map_err(WebError::from)?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(AssetInfoBody(info))))
}

/// Only provenance for the current desired revision can be shown as an active contract.
async fn current_contract(
    path: web::Path<publication::ContractChannel>,
    state: web::Data<ManagementServices>,
) -> WebResult<EngineeringResponse<Option<PublicationRecordBody>>> {
    state
        .engineering_publication
        .current_contract(path.channel_id)
        .await
        .map(|output| EngineeringResponse(output.map(|record| record.map(PublicationRecordBody))))
        .map_err(WebError::from)
}

/// Admit one exact file field with cumulative bytes and one absolute upload deadline.
async fn read_file(
    mut multipart: Multipart,
    deadline: Instant,
    maximum: usize,
    engineering: &dyn Engineering,
) -> WebResult<AssetUploadRequest<Vec<u8>>> {
    let mut field = timeout_at(deadline, multipart.next())
        .await
        .map_err(|_| WebError::RequestTimeout)?
        .ok_or_else(|| WebError::BadRequest("one file field is required".into()))?
        .map_err(|error| WebError::BadRequest(format!("invalid multipart field: {error}")))?;
    if field.name() != Some(AssetUploadRequest::<Vec<u8>>::FIELD) {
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
            .ok_or_else(|| {
                engineering.record_original_file_limit_refusal();
                WebError::PayloadTooLarge
            })?;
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
    Ok(AssetUploadRequest { file: bytes })
}

type BrowseInput = BrowseRequest<BrowseLocation<String, Vec<NodeComponent>>>;

/// Resolve a native read-only location under the request's original admission.
async fn browse(
    path: web::Path<AssetPath<AssetDigest>>,
    request: RequestJson<BrowseInput>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<EngineeringResponse<BrowseBody>>> {
    let request = request.into_inner().map(|request| BrowseCommand {
        location: match request.location {
            BrowseLocation::DataSets {
                server,
                domain,
                logical_node,
            } => NativeLocation::DataSets {
                server,
                domain,
                logical_node,
            },
            BrowseLocation::ReportControls {
                server,
                domain,
                logical_node,
            } => NativeLocation::ReportControls {
                server,
                domain,
                logical_node,
            },
            BrowseLocation::DataSetMembers {
                server,
                domain,
                logical_node,
                data_set,
            } => NativeLocation::DataSetMembers {
                server,
                domain,
                logical_node,
                data_set,
            },
            BrowseLocation::AccessPoints { server } => NativeLocation::AccessPoints { server },
            BrowseLocation::NetworkAddresses {
                server,
                access_point,
            } => NativeLocation::NetworkAddresses {
                server,
                access_point,
            },
            BrowseLocation::AddressParameters {
                server,
                access_point,
                network,
            } => NativeLocation::AddressParameters {
                server,
                access_point,
                network,
            },
            BrowseLocation::LogicalDevices { server } => NativeLocation::LogicalDevices { server },
            BrowseLocation::LogicalNodes { server, domain } => {
                NativeLocation::LogicalNodes { server, domain }
            }
            BrowseLocation::Data {
                server,
                domain,
                logical_node,
                path,
            } => NativeLocation::Data {
                server,
                domain,
                logical_node,
                path,
            },
            BrowseLocation::EnumerationValues {
                server,
                domain,
                logical_node,
                path,
            } => NativeLocation::EnumerationValues {
                server,
                domain,
                logical_node,
                path,
            },
        },
        offset: request.offset,
        limit: request.limit,
    });
    state
        .engineering
        .browse(path.digest, request)
        .await
        .map(|result| {
            result
                .map(|output| EngineeringResponse(output.map(BrowseBody)))
                .map_err(WebError::from)
        })
}

type MmsMappingInput = mms::MappingRequest<PointMapping, ReportMapping>;
type GooseMappingInput = goose::MappingRequest<
    engineering_goose_publication::Device,
    engineering_goose_publication::Source,
    engineering_goose_publication::Point,
>;

fn mms_mapping(input: MmsMappingInput) -> MappingRequest {
    MappingRequest {
        server: input.server,
        access_point: input.access_point,
        points: input.points,
        reports: input.reports,
    }
}

/// Complete proposal compilation is authorized as engineering preparation, without activation.
async fn mapping(
    path: web::Path<AssetPath<AssetDigest>>,
    input: EngineeringJson<MmsMappingInput>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<EngineeringResponse<MappingBody>>> {
    let EngineeringJson {
        value: request,
        admission: _admission,
    } = input;
    state
        .engineering
        .compile_mapping(path.digest, request.map(mms_mapping))
        .await
        .map(|result| {
            result
                .map(|output| EngineeringResponse(output.map(MappingBody)))
                .map_err(WebError::from)
        })
}

type PublicationInput = publication::PublicationRequest<
    publication::PublicationTarget<ConfigurationRevision>,
    publication::PublicationChannel<Status, ReportType>,
    publication::PublicationAcquisition<MmsMappingInput, GooseMappingInput, IedContract>,
>;
type PublishInput = publication::PublishRequest<PublicationInput, AssetDigest>;

fn publication_command(request: PublicationInput) -> PublicationRequest {
    let channel = request.channel;
    PublicationRequest {
        target: match request.target {
            publication::PublicationTarget::Create {} => PublicationTarget::Create,
            publication::PublicationTarget::Replace {
                channel_id,
                base_revision,
            } => PublicationTarget::Replace {
                channel_id,
                base_revision,
            },
        },
        channel: PublicationChannel {
            name: channel.name,
            driver_id: channel.driver_id,
            status: channel.status,
            period: channel.period,
            report_type: channel.report_type,
            connection_policy: connection_settings(channel.connection_policy),
            connection_config: channel.connection_config,
        },
        acquisition: match request.acquisition {
            publication::PublicationAcquisition::Mms { mapping, contract } => {
                PublicationAcquisition::Mms {
                    mapping: mms_mapping(mapping),
                    contract,
                }
            }
            publication::PublicationAcquisition::Goose { mapping } => {
                PublicationAcquisition::Goose {
                    mapping: engineering_goose_publication::MappingRequest {
                        devices: mapping.devices,
                        sources: mapping.sources,
                        points: mapping.points,
                    },
                }
            }
        },
    }
}

/// Every preview binds the complete source, desired topology and loaded driver identity.
async fn publication_preview(
    path: web::Path<AssetPath<AssetDigest>>,
    input: EngineeringJson<PublicationInput>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<EngineeringResponse<PublicationPreviewBody>>> {
    let EngineeringJson {
        value: request,
        admission: _admission,
    } = input;
    state
        .engineering_publication
        .preview(path.digest, request.map(publication_command))
        .await
        .map(|result| {
            result
                .map(|output| EngineeringResponse(output.map(PublicationPreviewBody)))
                .map_err(WebError::from)
        })
}

/// A receipt acknowledges committed desired state and carries the actual activation outcome.
async fn publish(
    path: web::Path<AssetPath<AssetDigest>>,
    context: RequestContext,
    input: EngineeringJson<PublishInput>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<CustomizeResponder<WebResponse<PublicationReceiptBody>>>> {
    let EngineeringJson {
        value: request,
        admission: _admission,
    } = input;
    let principal = match context.principal {
        Some(principal) => principal,
        None => return request.map(|_| Err(WebError::Unauthorized)),
    };
    let command = request.map(|request| PublishRequest {
        proposal: publication_command(request.proposal),
        preview_digest: request.preview_digest,
    });
    state
        .engineering_publication
        .publish(path.digest, command, principal)
        .await
        .map(|result| {
            result
                .map(|receipt| {
                    WebResponse::ok(PublicationReceiptBody(receipt))
                        .customize()
                        .with_status(StatusCode::ACCEPTED)
                        .insert_header((header::CACHE_CONTROL, "no-store"))
                })
                .map_err(WebError::from)
        })
}
