//! Authenticated onboarding endpoints. Navigation never issues a native engineering request.

mod access;
pub(super) mod edits;
mod projection;
mod publication;
mod task;
mod verification;
mod workbook;

use super::import::transport::Service;
use crate::{
    ingress::{ApiJsonLimits, RequestJson},
    middleware::RequestContext,
    rbac::{has_any_role, has_permission, has_scope},
    response::{error::WebError, handler, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{
    http::Method,
    web::{self, Data, Path, Query, ServiceConfig},
};
use ng_gateway_contracts::management::{
    commissioning::{
        AttachSource, CapacityView, ChangeView, CreateDraft, DraftIdentity, DraftListQuery,
        DraftListScope, DraftListView, DraftVersionView, DraftView, EntryPage, EntryQuery,
        InstalledDriver, InventoryRequest, InventoryView, LabEndpoint, OccupancyView, OptionsView,
        SelectEntries, UpdateDraft, VersionView, VersionsQuery, VersionsView, WorkbookLimits,
    },
    connection::DecimalU64,
};
use ng_gateway_domain::{
    domain::{
        commissioning::{
            candidate::CandidateFilter, history::Query as HistoryQuery, inventory::Request,
            limits::Occupancy, List, PageRequest,
        },
        configuration::edit::Operation,
    },
    error::rbac::RBACError,
    ports::commissioning::{Operator, Revision},
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use serde::Deserialize;
use uuid::Uuid;

/// Sole device onboarding namespace.
pub(super) const ROUTER_PREFIX: &str = "/commissioning";

/// Only explicitly requested tasks may use live or isolated driver resources.
pub(super) fn configure_routes(cfg: &mut ServiceConfig, limits: ApiJsonLimits) {
    cfg.app_data(limits.management)
        .route("/options", web::get().to(options))
        .route("/control-access", web::get().to(access::read))
        .route(
            "/control-access",
            web::put().to(handler::RetainedHandler(access::write)),
        )
        .route("/channels/{id}/versions", web::get().to(versions))
        .route("/drafts", web::get().to(directory))
        .route("/drafts", web::post().to(handler::RetainedHandler(open)))
        .route("/drafts/{id}", web::get().to(detail))
        .route(
            "/drafts/{id}",
            web::patch().to(handler::RetainedHandler(patch)),
        )
        .route("/drafts/{id}", web::delete().to(close))
        .service(
            web::resource("/drafts/{id}/sources")
                .app_data(limits.engineering_mapping)
                .route(web::post().to(handler::RetainedHandler(attach))),
        )
        .route(
            "/drafts/{id}/workbook",
            web::get().to(handler::RetainedHandler(workbook::template)),
        )
        .route(
            "/drafts/{id}/workbook",
            web::post().to(handler::RetainedHandler(workbook::import)),
        )
        .route("/drafts/{id}/entries", web::get().to(entries))
        .route(
            "/drafts/{id}/inventory",
            web::post().to(handler::RetainedHandler(analyze)),
        )
        .route(
            "/drafts/{id}/comparison",
            web::get().to(publication::comparison),
        )
        .route(
            "/drafts/{id}/tasks",
            web::post().to(handler::RetainedHandler(task::start)),
        )
        .route("/tasks/{id}", web::get().to(task::read))
        .route(
            "/tasks/{id}/commands",
            web::post().to(handler::RetainedHandler(task::command)),
        )
        .route("/tasks/{id}/stop", web::post().to(task::stop))
        .route(
            "/drafts/{id}/selections",
            web::post().to(handler::RetainedHandler(select)),
        )
        .route(
            "/drafts/{id}/preview",
            web::post().to(handler::RetainedHandler(publication::preview)),
        )
        .route(
            "/changes",
            web::post().to(handler::RetainedHandler(publication::submit)),
        )
        .route("/changes/{id}", web::get().to(result))
        .route(
            "/edits/{draft_id}/previews/{preview_id}",
            web::delete().to(edits::discard),
        )
        .route(
            "/changes/{id}/verification-runs",
            web::post().to(handler::RetainedHandler(verification::start)),
        )
        .route("/verification-runs/{id}", web::get().to(verification::read))
        .route(
            "/verification-runs/{id}/readbacks",
            web::post().to(handler::RetainedHandler(verification::inspect)),
        );
}

/// Coarse route permissions never replace the scope and session checks in Core and SQLite.
pub(super) async fn init_rbac_rules(
    prefix: &str,
    permissions: &dyn PermChecker,
) -> WebResult<(), RBACError> {
    permissions
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/verification-runs/{{id}}/readbacks"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:verify")?),
        )
        .await?;
    for method in [Method::GET, Method::PUT] {
        permissions
            .register(
                method,
                format!("{prefix}{ROUTER_PREFIX}/control-access"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("control:engineer")?),
            )
            .await?;
    }
    for suffix in [
        "/options",
        "/drafts",
        "/drafts/{id}",
        "/drafts/{id}/entries",
        "/tasks/{id}",
    ] {
        permissions
            .register(
                Method::GET,
                format!("{prefix}{ROUTER_PREFIX}{suffix}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                    .or(has_scope("engineering:read")?)
                    .or(has_scope("engineering:write")?)
                    .or(has_scope("engineering:publish")?),
            )
            .await?;
    }
    for (method, suffix) in [
        (Method::POST, "/drafts"),
        (Method::PATCH, "/drafts/{id}"),
        (Method::DELETE, "/drafts/{id}"),
        (Method::POST, "/drafts/{id}/sources"),
        (Method::GET, "/drafts/{id}/workbook"),
        (Method::POST, "/drafts/{id}/workbook"),
        (Method::POST, "/drafts/{id}/selections"),
        (Method::POST, "/drafts/{id}/inventory"),
        (Method::POST, "/drafts/{id}/tasks"),
        (Method::POST, "/tasks/{id}/commands"),
        (Method::POST, "/tasks/{id}/stop"),
    ] {
        permissions
            .register(
                method,
                format!("{prefix}{ROUTER_PREFIX}{suffix}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:write")?),
            )
            .await?;
    }
    for (method, suffix) in [
        (Method::POST, "/changes"),
        (Method::GET, "/changes/{id}"),
        (Method::DELETE, "/edits/{draft_id}/previews/{preview_id}"),
    ] {
        permissions
            .register(
                method,
                format!("{prefix}{ROUTER_PREFIX}{suffix}"),
                Box::new(has_permission(Operation::change_entry())),
            )
            .await?;
    }
    for suffix in ["/drafts/{id}/preview", "/changes/{id}/verification-runs"] {
        permissions
            .register(
                Method::POST,
                format!("{prefix}{ROUTER_PREFIX}{suffix}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:publish")?),
            )
            .await?;
    }
    for suffix in [
        "/channels/{id}/versions",
        "/drafts/{id}/comparison",
        "/verification-runs/{id}",
    ] {
        permissions
            .register(
                Method::GET,
                format!("{prefix}{ROUTER_PREFIX}{suffix}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("engineering:publish")?),
            )
            .await?;
    }
    Ok(())
}

/// Preserve original request arrival and the host-validated claims.
fn operator(context: RequestContext) -> WebResult<Operator> {
    Ok(Operator {
        principal: context.principal.ok_or(WebError::Unauthorized)?,
        received_at: context.received_at,
    })
}

async fn options(
    templates: Data<Service>,
    state: Data<ManagementServices>,
    context: RequestContext,
) -> WebResult<WebResponse<OptionsView>> {
    let info = state.commissioning.options(operator(context)?).await?;
    let limits = templates.policy().limits;
    let exact = |n: usize| {
        u64::try_from(n)
            .map(DecimalU64)
            .map_err(|_| WebError::ServiceUnavailable)
    };
    let meter = |entry: Occupancy| OccupancyView {
        used: DecimalU64(entry.used),
        limit: DecimalU64(entry.limit),
        available: DecimalU64(entry.available),
    };
    let capacity = info.capacity;
    Ok(WebResponse::ok(OptionsView {
        capacity: CapacityView {
            onboarding: meter(capacity.onboarding),
            previews: meter(capacity.previews),
            source_bytes: meter(capacity.source_bytes),
            original_files: meter(capacity.original_files),
            original_bytes: meter(capacity.original_bytes),
            evidence_bytes: meter(capacity.evidence_bytes),
            history_bytes: DecimalU64(capacity.history_bytes),
            publication_ceiling: DecimalU64(capacity.publication_ceiling),
            preview_bytes: DecimalU64(capacity.preview_bytes),
            onboarding_available: DecimalU64(capacity.onboarding_available),
            edit_available: DecimalU64(capacity.edit_available),
            retirement_pending: capacity.retirement_pending,
        },
        workbook: WorkbookLimits {
            file_bytes: exact(limits.max_file_bytes.min(info.max_input_bytes))?,
            expanded_bytes: DecimalU64(limits.max_expanded_bytes),
            entry_bytes: DecimalU64(limits.max_entry_bytes),
            cells: exact(limits.max_cells)?,
            row_bytes: exact(limits.max_mapped_bytes)?,
            rows: limits.max_rows.saturating_sub(1),
        },
        edit: info.edit,
        publish: info.publish,
        controls: info.controls,
        verify: info.verify,
        observe: info.observe,
        isolated: info.isolated,
        task_seconds: info.task_seconds,
        max_candidates: u32::try_from(info.max_candidates)
            .map_err(|_| WebError::ServiceUnavailable)?,
        page: u32::try_from(info.page).map_err(|_| WebError::ServiceUnavailable)?,
        max_input_bytes: DecimalU64(
            u64::try_from(info.max_input_bytes).map_err(|_| WebError::ServiceUnavailable)?,
        ),
        drivers: info
            .drivers
            .into_iter()
            .map(|driver| InstalledDriver {
                id: driver.id,
                name: driver.name,
                protocol: driver.protocol.to_string(),
                version: driver.version,
                observe: driver.observe,
                isolated: driver.isolated,
                services: driver.services,
                browse: driver.browse,
                interrogate: driver.interrogate,
                mms: driver.mms,
                methods: driver.methods,
            })
            .collect(),
        targets: info
            .targets
            .into_iter()
            .map(|(protocol, endpoint, requires_mms_tls)| LabEndpoint {
                protocol: protocol.to_string(),
                endpoint: endpoint.to_string(),
                requires_mms_tls,
            })
            .collect(),
    }))
}

async fn open(
    state: Data<ManagementServices>,
    context: RequestContext,
    body: RequestJson<CreateDraft>,
) -> RequestInput<WebResult<WebResponse<DraftVersionView>>> {
    body.into_inner()
        .then(|request| async move {
            let draft = state
                .commissioning
                .open(operator(context)?, projection::create(request)?)
                .await?;
            Ok(WebResponse::ok(projection::stamp(draft)?))
        })
        .await
}

async fn directory(
    state: Data<ManagementServices>,
    context: RequestContext,
    query: Query<DraftListQuery>,
) -> WebResult<WebResponse<DraftListView>> {
    let actor = operator(context)?;
    let query = query.into_inner();
    let scope = ("drafts", query.scope);
    let list = match query.scope {
        DraftListScope::Recent if query.cursor.is_none() => List::Recent,
        DraftListScope::Recent => {
            return Err(WebError::Conflict(
                "the recent list has no continuation".into(),
            ))
        }
        DraftListScope::Editable => List::Editable {
            before: query
                .cursor
                .as_deref()
                .map(|token| state.directory_cursors.open(&actor, &scope, token))
                .transpose()?,
        },
    };
    let page = state.commissioning.directory(actor.clone(), list).await?;
    let cursor = page
        .before
        .map(|end| {
            let key = u64::try_from(end).map_err(|_| WebError::ServiceUnavailable)?;
            state.directory_cursors.seal(&actor, &scope, key)
        })
        .transpose()?;
    Ok(WebResponse::ok(DraftListView {
        items: page
            .items
            .into_iter()
            .map(projection::summary)
            .collect::<WebResult<_>>()?,
        cursor,
    }))
}

async fn detail(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<DraftIdentity>,
) -> WebResult<WebResponse<DraftView>> {
    let snapshot = state
        .commissioning
        .detail(operator(context)?, id.into_inner().0)
        .await?;
    Ok(WebResponse::ok(projection::detail(snapshot)?))
}

async fn patch(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    body: RequestJson<UpdateDraft>,
) -> RequestInput<WebResult<WebResponse<DraftVersionView>>> {
    body.into_inner()
        .then(|input| async move {
            let actor = operator(context)?;
            let version = projection::version(id.into_inner(), input.expected_draft_rev)?;
            let previous = state
                .commissioning
                .detail(actor.clone(), version.draft_id)
                .await?;
            if previous.draft.version != version {
                return Err(WebError::Conflict(
                    "draft was changed before this edit".into(),
                ));
            }
            let edit = projection::patch(input, previous.draft.target)?;
            let next = state.commissioning.revise(actor, version, edit).await?;
            Ok(WebResponse::ok(projection::stamp(next)?))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloseQuery {
    expected_draft_rev: DecimalU64,
}

async fn close(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    query: Query<CloseQuery>,
) -> WebResult<WebResponse<DraftVersionView>> {
    let version = projection::version(id.into_inner(), query.expected_draft_rev)?;
    let retired = state
        .commissioning
        .revise(operator(context)?, version, Revision::Close)
        .await?;
    Ok(WebResponse::ok(projection::stamp(retired)?))
}

async fn attach(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    body: RequestJson<AttachSource>,
) -> RequestInput<WebResult<WebResponse<DraftVersionView>>> {
    body.into_inner()
        .then(|input| async move {
            let version = projection::version(id.into_inner(), input.expected_draft_rev)?;
            let source = projection::source(input)?;
            let next = state
                .commissioning
                .revise(operator(context)?, version, source)
                .await?;
            Ok(WebResponse::ok(projection::stamp(next)?))
        })
        .await
}

async fn entries(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    query: Query<EntryQuery>,
) -> WebResult<WebResponse<EntryPage>> {
    let query = query.into_inner();
    let actor = operator(context)?;
    if query.ordinal.is_some()
        && (query.ordinal == Some(0)
            || query.count.is_some()
            || query.cursor.is_some()
            || query.selected_only
            || query.parent.is_some()
            || query.search.is_some()
            || query.purpose.is_some()
            || query.inventory_id.is_some()
            || query.disposition.is_some())
    {
        return Err(WebError::BadRequest(
            "use a single positive ordinal without page filters".into(),
        ));
    }
    let mut request = PageRequest {
        version: projection::version(id.into_inner(), query.draft_rev)?,
        source_id: query.source_id,
        after: query.ordinal.map_or(0, |o| o - 1),
        count: query
            .ordinal
            .map_or_else(|| query.count.unwrap_or(64), |_| 1),
        bytes: 0,
        filter: CandidateFilter {
            inventory_id: query.inventory_id,
            disposition: query.disposition,
            parent: query.parent,
            search: query.search,
            purpose: query.purpose,
            selected_only: query.selected_only,
        },
    };
    request.filter.validate()?;
    if let Some(cursor) = query.cursor {
        request.after = state.directory_cursors.open(&actor, &request, &cursor)?;
    }
    let page = state
        .commissioning
        .browse(actor.clone(), request.clone())
        .await?;
    if let Some(ordinal) = query.ordinal {
        if page.entries.first().is_none_or(|item| item.0 != ordinal) {
            return Err(WebError::NotFound("candidate location".into()));
        }
    }
    let cursor = page
        .more_after
        .filter(|_| query.ordinal.is_none())
        .map(|next| state.directory_cursors.seal(&actor, &request, next))
        .transpose()?;
    Ok(WebResponse::ok(EntryPage {
        draft_rev: query.draft_rev,
        source_id: query.source_id,
        entries: page
            .entries
            .into_iter()
            .map(|entry| {
                let mark = page.marks.get(&entry.0).copied();
                projection::entry(entry, mark)
            })
            .collect::<WebResult<_>>()?,
        cursor,
    }))
}

async fn versions(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<i32>,
    query: Query<VersionsQuery>,
) -> WebResult<WebResponse<VersionsView>> {
    let integer = |v: DecimalU64| {
        i64::try_from(v.0).map_err(|_| WebError::BadRequest("invalid history position".into()))
    };
    let window = HistoryQuery {
        channel: id.into_inner(),
        head: query.head.map(integer).transpose()?,
        before: query.before.map(integer).transpose()?,
    };
    let page = state
        .commissioning
        .versions(operator(context)?, window)
        .await?;
    let rows = page
        .versions
        .into_iter()
        .map(|row| {
            Ok(VersionView {
                revision: projection::decimal(row.revision)?,
                content_sha256: hex::encode(row.digest),
                created_ms: projection::decimal(row.created_ms)?,
                restored_from: row.restored_from.map(projection::decimal).transpose()?,
                change_id: row.change,
                bytes: row.bytes,
            })
        })
        .collect::<WebResult<Vec<_>>>()?;
    Ok(WebResponse::ok(VersionsView {
        channel_id: page.channel,
        head: projection::decimal(page.head)?,
        applied: page.applied.map(projection::decimal).transpose()?,
        before: page.before.map(projection::decimal).transpose()?,
        versions: rows,
    }))
}

async fn analyze(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    body: RequestJson<InventoryRequest>,
) -> RequestInput<WebResult<WebResponse<InventoryView>>> {
    body.into_inner()
        .then(|input| async move {
            let version = projection::version(id.into_inner(), input.expected_draft_rev)?;
            let source_id = input.source_id;
            let result = state
                .commissioning
                .inventory(
                    operator(context)?,
                    Request {
                        version,
                        source_id,
                        device_ref: input.device_ref,
                    },
                )
                .await?;
            Ok(WebResponse::ok(InventoryView {
                inventory_id: result.inventory_id,
                source_id,
                draft_rev: projection::decimal(version.revision)?,
                installed_revision: result
                    .installed_revision
                    .map(projection::decimal)
                    .transpose()?,
                unseen: result.unseen,
                counts: result.counts,
                expires_ms: projection::decimal(result.expires_ms)?,
            }))
        })
        .await
}

async fn select(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    body: RequestJson<SelectEntries>,
) -> RequestInput<WebResult<WebResponse<DraftVersionView>>> {
    body.into_inner()
        .then(|input| async move {
            let version = projection::version(id.into_inner(), input.expected_draft_rev)?;
            let edit = projection::selection(input)?;
            let next = state
                .commissioning
                .revise(operator(context)?, version, edit)
                .await?;
            Ok(WebResponse::ok(projection::stamp(next)?))
        })
        .await
}

async fn result(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
) -> WebResult<WebResponse<ChangeView>> {
    let receipt = state
        .commissioning
        .result(operator(context)?, id.into_inner().try_into()?)
        .await?;
    Ok(WebResponse::ok(projection::receipt(receipt)?))
}
