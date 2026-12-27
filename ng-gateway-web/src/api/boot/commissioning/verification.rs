//! A browser can narrow a window and read facts, never upload evidence or request a data replay.

use super::{operator, projection::decimal};
use crate::{
    ingress::RequestJson,
    middleware::RequestContext,
    response::{WebResponse, WebResult},
    ManagementServices,
};
use actix_web::web::{Data, Path, Query};
use ng_gateway_contracts::management::{
    commissioning::{
        DeliveryView, InspectDelivery, InspectionView, StartVerification, VerificationMember,
        VerificationPage, VerificationQuery, VerificationStarted, VerificationSummary,
    },
    connection::DecimalU64,
};
use ng_gateway_domain::{
    domain::commissioning::verification::{self, Readback, Recheck, Scope, Summary},
    web::input::RequestInput,
};
use uuid::Uuid;

pub(super) fn summary(item: Summary) -> WebResult<VerificationSummary> {
    let attempt = item.attempt;
    Ok(VerificationSummary {
        run_id: item.run_id.into(),
        change_id: item.change_id.into(),
        channel_id: attempt.channel_id,
        revision: DecimalU64(attempt.revision),
        attempt: DecimalU64(attempt.number),
        boot_id: attempt.boot_id,
        predecessor: item.predecessor.map(Into::into),
        started_ms: decimal(item.started_ms)?,
        deadline_ms: decimal(item.deadline_ms)?,
        finished_ms: item.finished_ms.map(decimal).transpose()?,
        state: item.state,
        activated: item.activated,
        expected: item.expected,
        observed: item.observed,
        qualified: item.qualified,
        gaps: DecimalU64(item.gaps),
    })
}

pub(super) async fn read(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    query: Query<VerificationQuery>,
) -> WebResult<WebResponse<VerificationPage>> {
    let query = verification::Query {
        run_id: id.into_inner().try_into()?,
        after: query.after.unwrap_or(0),
        limit: query.limit.unwrap_or(64),
        point_id: query.point_id,
        app_id: query.app_id,
    };
    let page = state
        .commissioning
        .verification(operator(context)?, query)
        .await?;
    Ok(WebResponse::ok(VerificationPage {
        summary: summary(page.summary)?,
        applications: page.scope.applications,
        next: page.next,
        rows: page
            .rows
            .into_iter()
            .map(|entry| {
                Ok(VerificationMember {
                    point_id: entry.point_id,
                    device_id: entry.device_id,
                    key: entry.key,
                    source: entry.source.map(super::projection::source_location),
                    first_qualified: entry.first_qualified,
                    first: entry.first,
                    subsequent_qualified: entry.subsequent_qualified,
                    more_outputs: entry.more_outputs,
                    outputs: entry
                        .outputs
                        .into_iter()
                        .map(|item| {
                            Ok(DeliveryView {
                                app_id: item.app_id,
                                field: item.field,
                                kind: item.kind,
                                observed_ms: decimal(item.observed_ms)?,
                                original: item.original,
                            })
                        })
                        .collect::<WebResult<Vec<_>>>()?,
                })
            })
            .collect::<WebResult<Vec<_>>>()?,
    }))
}

pub(super) async fn start(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    body: RequestJson<StartVerification>,
) -> RequestInput<WebResult<WebResponse<VerificationStarted>>> {
    body.into_inner()
        .then(|input| async move {
            let request = Recheck {
                change_id: id.into_inner().try_into()?,
                channel_id: input.channel_id,
                revision: i64::try_from(input.revision.0)
                    .ok()
                    .and_then(|n| n.try_into().ok())
                    .ok_or_else(|| {
                        crate::response::error::WebError::BadRequest(
                            "invalid channel revision".into(),
                        )
                    })?,
                scope: Scope {
                    points: input.points,
                    applications: input.applications,
                },
            };
            let run_id = state
                .commissioning
                .recheck(operator(context)?, request)
                .await?;
            Ok(WebResponse::ok(VerificationStarted {
                run_id: run_id.into(),
            }))
        })
        .await
}

pub(super) async fn inspect(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    body: RequestJson<InspectDelivery>,
) -> RequestInput<WebResult<WebResponse<InspectionView>>> {
    body.into_inner()
        .then(|input| async move {
            let target = Readback {
                run_id: id.into_inner().try_into()?,
                check_id: input.check_id.try_into()?,
                delivery_id: input.delivery_id,
                point_id: input.point_id,
                app_id: input.app_id,
            };
            let result = state
                .commissioning
                .inspect(operator(context)?, target)
                .await?;
            Ok(WebResponse::ok(InspectionView {
                check_id: target.check_id.into(),
                run_id: target.run_id.into(),
                point_id: target.point_id,
                app_id: target.app_id,
                delivery_id: target.delivery_id,
                reader: result.reader,
                observed_sha256: result.observed_sha256.map(|value| value.0.into()),
                receipt_sha256: result.receipt_sha256.0.into(),
                finished_ms: result.finished_ms.to_string(),
                finding: result.finding,
            }))
        })
        .await
}
