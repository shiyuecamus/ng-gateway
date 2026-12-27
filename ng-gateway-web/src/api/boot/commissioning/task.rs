//! Draft-scoped task controls. Credentials, scope and lease start come from the authenticated host.

use super::{operator, projection};
use crate::{
    ingress::RequestJson,
    middleware::RequestContext,
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::web::{Data, Path};
use ng_gateway_contracts::management::{
    commissioning::{StartMode, StartTask, TaskOperation, TaskOperationKind, TaskView},
    connection::DecimalU64,
};
use ng_gateway_domain::{
    domain::commissioning::task::{Operation, Phase, Progress, Start},
    web::input::RequestInput,
};
use std::sync::Arc;
use uuid::Uuid;

fn progress(task: Progress) -> WebResult<WebResponse<TaskView>> {
    let phase = match task.phase {
        Phase::Preparing => "preparing",
        Phase::Connecting => "connecting",
        Phase::Connected => "connected",
        Phase::Observing => "observing",
        Phase::Reading => "reading",
        Phase::Stopping => "stopping",
        Phase::Completed => "completed",
        Phase::Partial => "partial",
        Phase::Cancelled => "cancelled",
        Phase::Expired => "expired",
        Phase::Failed => "failed",
        Phase::CleanupUnconfirmed => "cleanup_unconfirmed",
    };
    let revision = projection::stamp(task.version)?;
    Ok(WebResponse::ok(TaskView {
        task_id: task.id,
        draft_id: revision.draft_id,
        draft_rev: revision.draft_rev,
        phase: phase.to_owned(),
        generation: task.generation,
        expires_ms: DecimalU64(
            u64::try_from(task.expires_ms).map_err(|_| WebError::ServiceUnavailable)?,
        ),
        entries: task.entries,
        gaps: task.gaps,
        source_id: task.source_id,
        detail: task.detail,
        problem: task.problem.map(|v| v.to_string()),
        browsed: task.browsed,
        services: task.services,
        directory: task.directory,
        interrogation: task.interrogation,
        mms: task.mms,
    }))
}

pub(super) async fn start(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    body: RequestJson<StartTask>,
) -> RequestInput<WebResult<WebResponse<TaskView>>> {
    body.into_inner()
        .then(|input| async move {
            let version = projection::version(id.into_inner(), input.expected_draft_rev)?;
            let duration_secs = input.duration_secs;
            let operation = match (input.mode, input.endpoint, input.device) {
                (StartMode::Observe, None, device)
                    if device
                        .as_ref()
                        .is_none_or(|s| !s.is_empty() && s.len() <= 256) =>
                {
                    Start::Observe {
                        duration_secs,
                        device,
                    }
                }
                (StartMode::Connect, Some(endpoint), None) => Start::Connect {
                    duration_secs,
                    endpoint: endpoint.parse().map_err(|_| {
                        WebError::BadRequest("expected a literal endpoint and port".into())
                    })?,
                },
                _ => {
                    return Err(WebError::BadRequest(
                        "invalid task mode or target fields".into(),
                    ))
                }
            };
            progress(
                Arc::clone(&state.commissioning)
                    .start(operator(context)?, version, operation)
                    .await?,
            )
        })
        .await
}

pub(super) async fn read(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
) -> WebResult<WebResponse<TaskView>> {
    progress(
        state
            .commissioning
            .task(operator(context)?, id.into_inner())
            .await?,
    )
}

pub(super) async fn command(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
    body: RequestJson<TaskOperation>,
) -> RequestInput<WebResult<WebResponse<TaskView>>> {
    body.into_inner()
        .then(|input| async move {
            let version = projection::version(input.draft_id, input.expected_draft_rev)?;
            if matches!(input.operation, TaskOperationKind::Mms) == input.domains.is_empty() {
                return Err(WebError::BadRequest(
                    "select domains only for an isolated MMS capture".into(),
                ));
            }
            let op = match (input.operation, input.parent, input.ca, input.qualifier) {
                (TaskOperationKind::Mms, None, None, None) => Operation::Mms {
                    domains: input.domains,
                },
                (TaskOperationKind::Services, None, None, None) => Operation::Services,
                (TaskOperationKind::Browse, Some(parent), None, None) => {
                    Operation::Browse { parent }
                }
                (
                    kind @ (TaskOperationKind::General | TaskOperationKind::Counter),
                    None,
                    Some(ca),
                    Some(qualifier),
                ) => Operation::Interrogate {
                    ca,
                    qualifier,
                    counter: matches!(kind, TaskOperationKind::Counter),
                },
                _ => {
                    return Err(WebError::BadRequest(
                        "invalid command fields for this operation".into(),
                    ))
                }
            };
            progress(
                state
                    .commissioning
                    .command(operator(context)?, id.into_inner(), version, op)
                    .await?,
            )
        })
        .await
}

pub(super) async fn stop(
    state: Data<ManagementServices>,
    context: RequestContext,
    id: Path<Uuid>,
) -> WebResult<WebResponse<TaskView>> {
    progress(
        state
            .commissioning
            .stop(operator(context)?, id.into_inner())
            .await?,
    )
}
