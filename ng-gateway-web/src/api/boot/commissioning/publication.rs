//! A preview is independently compiled by the host. A confirmation contains no mutable rows.

use super::{
    operator,
    projection::{self, decimal, receipt, storage, version},
};
use crate::{
    ingress::RequestJson,
    middleware::RequestContext,
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::web::{Data, Path, Query};
use ng_gateway_contracts::management::commissioning::{
    ChangeView, ComparisonEntry, ComparisonPage, ComparisonQuery, DifferenceView, RecipientView,
    ReviewDraft, ReviewView, SubmitChange,
};
use ng_gateway_domain::{
    domain::commissioning::{
        comparison::Query as DomainComparisonQuery,
        limits::Assessed,
        publication::{Activation, Confirmation, Difference, Preview, ReviewDigest},
    },
    web::input::RequestInput,
};
use uuid::Uuid;

fn difference(item: Difference) -> DifferenceView {
    DifferenceView {
        source_id: item.source_id,
        ordinal: item.ordinal,
        existing_id: item.existing_id,
        key: item.key,
        reason: item.reason.to_string(),
    }
}

fn view(assessed: Assessed<Preview>) -> WebResult<ReviewView> {
    let preview = assessed.review;
    let impact = preview.impact;
    let can_publish = impact.changed() && impact.conflict_count == 0 && assessed.storage.fits();
    let activation = match impact.activation {
        Activation::Disabled => "disabled",
        Activation::Start => "start",
        Activation::Metadata => "metadata",
        Activation::InSession => "in_session",
        Activation::Reconnect => "reconnect",
    };
    Ok(ReviewView {
        storage: storage(assessed.storage),
        restored_from: impact.restored_from.map(decimal).transpose()?,
        edited_devices: impact.edited_devices,
        removed_devices: impact.removed_devices,
        base_revision: impact.base_revision.map(decimal).transpose()?,
        breakdown: impact.breakdown,
        channel_changed: impact.channel_changed,
        engineering_changed: impact.engineering_changed,
        report_activation: impact.report_activation,
        goose_subscriptions: impact.goose_subscriptions,
        preview_id: preview.id.into(),
        draft_id: preview.version.draft_id,
        draft_rev: decimal(preview.version.revision)?,
        preview_digest: preview.digest.to_string(),
        expires_ms: decimal(preview.expires_ms)?,
        activation: activation.into(),
        desired: impact.desired.map(decimal).transpose()?,
        applied: impact.applied.map(decimal).transpose()?,
        new_devices: impact.new_devices,
        new_points: impact.new_points,
        new_actions: impact.new_actions,
        control_targets: impact.control_targets,
        changed: impact.changed,
        retained: impact.retained,
        removed: impact.removed,
        unobserved: impact.unobserved,
        conflict_count: impact.conflict_count,
        conflicts: impact.conflicts.into_iter().map(difference).collect(),
        differences: impact.differences.into_iter().map(difference).collect(),
        applications: impact
            .applications
            .into_iter()
            .map(|app| {
                Ok(RecipientView {
                    id: app.id,
                    name: app.name,
                    plugin: app.plugin,
                    enabled: app.enabled,
                    all_devices: app.all_devices,
                    revision: decimal(app.revision)?,
                    applied: app.applied.map(decimal).transpose()?,
                })
            })
            .collect::<WebResult<_>>()?,
        retired_grants: impact.retired_grants,
        stale_feedback: impact.stale_feedback,
        reconnect_channels: impact.reconnect_channels,
        can_publish,
    })
}

pub(super) async fn preview(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    body: RequestJson<ReviewDraft>,
) -> RequestInput<WebResult<WebResponse<ReviewView>>> {
    body.into_inner()
        .then(|input| async move {
            let version = version(id.into_inner(), input.expected_draft_rev)?;
            let review = state
                .commissioning
                .review(operator(context)?, version)
                .await?;
            Ok(WebResponse::ok(view(review)?))
        })
        .await
}

fn confirmation(request: SubmitChange) -> WebResult<Confirmation> {
    let digest = request
        .preview_digest
        .parse::<ReviewDigest>()
        .map_err(|_| WebError::BadRequest("invalid canonical preview digest".into()))?;
    Ok(Confirmation {
        change_id: request.change_id.try_into()?,
        version: version(request.draft_id, request.draft_rev)?,
        preview_id: request.preview_id.try_into()?,
        preview_digest: digest,
        confirmed_reconnect_channels: request.confirmed_reconnect_channels,
    })
}

pub(super) async fn submit(
    state: Data<ManagementServices>,
    context: RequestContext,
    body: RequestJson<SubmitChange>,
) -> RequestInput<WebResult<WebResponse<ChangeView>>> {
    let input = body.into_inner();
    let actor = match operator(context) {
        Ok(actor) => actor,
        Err(error) => return input.map(|_| Err(error)),
    };
    let confirmed = match input.map(confirmation).transpose() {
        Ok(value) => value,
        Err(error) => return error.map(Err),
    };
    state
        .commissioning
        .publish(actor, confirmed)
        .await
        .map(|item| Ok(WebResponse::ok(receipt(item?)?)))
}

/// A token issued for a candidate, other preview or other category must not advance this page.
pub(super) async fn comparison(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    query: Query<ComparisonQuery>,
) -> WebResult<WebResponse<ComparisonPage>> {
    let query = query.into_inner();
    let actor = operator(context)?;
    let mut scope = DomainComparisonQuery {
        version: version(id.into_inner(), query.draft_rev)?,
        class: query.category,
        preview_id: query.preview_id.try_into()?,
        start: 0,
    };
    if let Some(cursor) = query.cursor {
        scope.start = state.directory_cursors.open(&actor, &scope, &cursor)?;
    }
    let page = state.commissioning.comparison(actor.clone(), scope).await?;
    let cursor = page
        .next
        .map(|next| state.directory_cursors.seal(&actor, &scope, next))
        .transpose()?;
    Ok(WebResponse::ok(ComparisonPage {
        preview_id: scope.preview_id.into(),
        draft_rev: query.draft_rev,
        category: scope.class,
        total: page.total,
        start: scope.start,
        cursor,
        items: page
            .items
            .into_iter()
            .map(|item| ComparisonEntry {
                kind: item.kind.into(),
                reason: item.reason.to_string(),
                overlaps: item.overlaps.into_iter().map(|v| v.to_string()).collect(),
                key: item.key,
                device_id: item.device_id,
                existing_id: item.existing_id,
                proposed_id: item.proposed_id,
                previous: item.previous.map(projection::source_location),
                source: item.source.map(projection::source_location),
                adopted: item.adopted,
                base: item.base,
                current: item.current,
                offered: item.offered,
                proposed: item.proposed,
                choice: item.choice,
            })
            .collect(),
    }))
}
