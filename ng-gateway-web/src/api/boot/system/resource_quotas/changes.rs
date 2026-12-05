//! Persist each confirmed TOML edit before publishing it to the original live owner.

use super::{super::SettingsRead, audit_permission, configure_permission, LiveQuota};
use crate::{
    api::boot::system,
    ingress::{RequestArrival, RequestJson},
    middleware::RequestContext,
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::web;
use ng_gateway_common::settings::resource_quotas::{PreparedQuotaPolicy, QuotaFileWriter};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, Permission},
    domain::resource_quota::{
        GlobalQuotaPatch, QuotaAmount,
        QuotaChangePhase::{
            Applied, DesiredCommitted, PermissionRevoked, Prepared, RecoveryRequired,
            SourceConflict,
        },
        QuotaChangeReceipt, QuotaChangeRequest,
    },
    error::auth::AuthError,
    ports::{
        quota_journal::{QuotaChange, QuotaIntent, QuotaIntentFamily, QuotaSelection},
        runtime_quotas::{QuotaApplyContext, QuotaPublicationGrant},
    },
    web::input::RequestInput,
};
use uuid::Uuid;
use web::{Data, Path};

/// Apply one stable request through the original bounded HTTP task owner.
pub(in crate::api::boot::system) async fn change<P: LiveQuota>(
    arrival: RequestArrival,
    context: RequestContext,
    state: Data<ManagementServices>,
    settings: Data<SettingsRead>,
    input: RequestJson<QuotaChangeRequest<P>>,
) -> RequestInput<WebResult<WebResponse<QuotaChangeReceipt<P>>>> {
    let input = input.into_inner();
    let Some(principal) = context.principal else {
        return input.map(|_| Err(WebError::Unauthorized));
    };
    let native = arrival.clone();
    arrival
        .run_input(input, move |request, witness| async move {
            apply(&native, &witness, &state, &settings, &principal, request)
                .await
                .map(WebResponse::ok)
        })
        .await
}

/// Read a durable receipt without requesting a runtime effect.
pub(in crate::api::boot::system) async fn status<P: QuotaIntentFamily>(
    path: Path<Uuid>,
    context: RequestContext,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<QuotaChangeReceipt<P>>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let operation = state
        .read_quota_changes()?
        .read::<P>(QuotaSelection::Operation(path.into_inner()))
        .await?
        .ok_or_else(missing_change)?;
    if operation.actor_id() != principal.user_id {
        let allowed = state
            .authentication
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &audit_permission(),
            )
            .await?;
        if !allowed.allowed {
            return Err(missing_change());
        }
    }
    Ok(WebResponse::ok(operation.receipt().clone()))
}

/// Recover the current caller's operation identity after a lost HTTP acknowledgement.
pub(in crate::api::boot::system) async fn find_by_request<P: QuotaIntentFamily>(
    path: Path<Uuid>,
    context: RequestContext,
    state: Data<ManagementServices>,
) -> WebResult<WebResponse<Option<QuotaChangeReceipt<P>>>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let operation = state
        .read_quota_changes()?
        .read::<P>(QuotaSelection::Request {
            actor_id: principal.user_id,
            request_id: path.into_inner(),
        })
        .await?;
    Ok(WebResponse::ok(
        operation.map(|change| change.receipt().clone()),
    ))
}

/// Re-evaluate persisted authority after entering the original request work owner.
pub(super) async fn current_grant(
    authority: &dyn AuthenticationAuthority,
    principal: &AuthenticatedPrincipal,
    permission: &Permission,
) -> WebResult<QuotaPublicationGrant> {
    let session = authority.session_lease(principal).await?;
    let decision = authority
        .authorize(
            principal.user_id,
            principal.credential_generation,
            permission,
        )
        .await?;
    if !decision.allowed {
        return Err(AuthError::Forbidden.into());
    }
    let grant =
        QuotaPublicationGrant::new(session, authority.policy_events(), decision.policy_revision);
    grant.check()?;
    Ok(grant)
}

async fn apply<P: LiveQuota>(
    native: &RequestArrival,
    witness: &RequestInput<()>,
    state: &ManagementServices,
    settings: &SettingsRead,
    principal: &AuthenticatedPrincipal,
    request: QuotaChangeRequest<P>,
) -> WebResult<QuotaChangeReceipt<P>> {
    if request.request_id.is_nil() {
        return Err(WebError::BadRequest(
            "An idempotency key is required".into(),
        ));
    }
    // An unrelated settings patch shares this writer and cannot replace the file
    // between our initial read, journal, replacement and runtime readback.
    let _settings_guard = system::SYSTEM_SETTINGS_PATCH_LOCK
        .try_lock()
        .map_err(|_| WebError::TooManyRequests)?;
    let authority = state.authentication.as_ref();
    current_grant(authority, principal, &configure_permission()).await?;
    let settings = settings.current()?.clone();
    let previous = state
        .quota_changes
        .read::<P>(QuotaSelection::Request {
            actor_id: principal.user_id,
            request_id: request.request_id,
        })
        .await?;
    if let Some(previous) = &previous {
        if previous.intent.edit != request.edit {
            return Err(WebError::Conflict(
                "The idempotency key belongs to a different quota edit".into(),
            ));
        }
        if matches!(
            previous.receipt().phase,
            Applied | SourceConflict | PermissionRevoked
        ) {
            return Ok(previous.receipt().clone());
        }
    }
    // Preserve the source's actual file and parse backing until this complete
    // request retires, including any prepared bytes shared between native phases.
    native.reserve_quota_source(witness)?;
    let owner = state.runtime_quotas.as_ref();
    let writer = native
        .blocking(witness.context(), settings, |settings| {
            QuotaFileWriter::open(&settings).map_err(WebError::from)
        })
        .await?;
    let (mut operation, pending) = if let Some(previous) = previous {
        let intent = previous.intent.clone();
        let phase = previous.receipt().phase;
        let pending = native
            .blocking(
                witness.context(),
                (writer, intent),
                move |(writer, intent)| resume_file(writer, &intent, phase == DesiredCommitted),
            )
            .await?;
        (previous, pending)
    } else {
        let expected = request.edit.expected_source_hash.clone();
        let patch = request.edit.patch;
        let prepared = native
            .blocking(
                witness.context(),
                (writer, expected),
                move |(writer, expected)| {
                    writer
                        .prepare(expected.as_deref(), patch)
                        .map_err(WebError::from)
                },
            )
            .await?;
        let running = P::sample(owner)?;
        P::facts(&running).verify(
            request.edit.expected_owner_id,
            request.edit.expected_policy_revision,
        )?;
        if !P::has_policy(&running, &prepared.current()) {
            return Err(WebError::Conflict(
                "Configured resource policy differs from the running owner".into(),
            ));
        }
        P::validate_live_capacity(owner, &prepared.desired())?;
        current_grant(authority, principal, &configure_permission()).await?;
        let intent = QuotaIntent {
            source_id: prepared.source_id(),
            source_after: prepared.after_hash().to_owned(),
            previous: prepared.current(),
            desired: prepared.desired(),
            edit: request.edit,
        };
        let operation = state
            .quota_changes
            .prepare(principal.user_id, request.request_id, intent)
            .await?;
        (operation, FileWork::NeedsWrite(prepared))
    };
    let writer = match pending {
        FileWork::NeedsWrite(prepared) => {
            let running = P::sample(owner)?;
            let facts = P::facts(&running);
            if !facts.has_version(
                operation.intent.edit.expected_owner_id,
                operation.intent.edit.expected_policy_revision,
            ) || !P::has_policy(&running, &operation.intent.previous)
            {
                operation.advance(SourceConflict, None).await?;
                return Ok(operation.receipt().clone());
            }
            if !facts.accepting {
                return Err(WebError::ServiceUnavailable);
            }
            P::validate_live_capacity(owner, &prepared.desired())?;
            match persist(
                native,
                witness,
                authority,
                principal,
                &mut operation,
                prepared,
            )
            .await?
            {
                Some(writer) => writer,
                None => return Ok(operation.receipt().clone()),
            }
        }
        FileWork::AlreadySaved(writer) => writer,
        FileWork::Conflict => {
            operation.advance(SourceConflict, None).await?;
            return Ok(operation.receipt().clone());
        }
    };
    if operation.receipt().phase != DesiredCommitted {
        operation.advance(DesiredCommitted, None).await?;
    }
    let (_writer, policy) = native
        .blocking(
            witness.context(),
            (writer, operation.intent.source_after.clone()),
            |(writer, hash)| {
                let policy = writer.confirm_persisted::<P>(&hash)?;
                Ok((writer, policy))
            },
        )
        .await?;
    if policy != operation.intent.desired {
        operation.advance(SourceConflict, None).await?;
        return Ok(operation.receipt().clone());
    }
    let grant = current_grant(authority, principal, &configure_permission()).await?;
    let running = P::sample(owner)?;
    let facts = P::facts(&running);
    if !facts.accepting {
        return Err(WebError::ServiceUnavailable);
    }
    let matches = P::has_policy(&running, &policy);
    if P::REQUIRES_PROCESS_RESTART && !matches {
        return Ok(operation.receipt().clone());
    }
    let applied = if matches {
        grant.check()?;
        facts.witness
    } else {
        facts.verify(
            operation.intent.edit.expected_owner_id,
            operation.intent.edit.expected_policy_revision,
        )?;
        grant.check()?;
        let revision = P::publish(
            owner,
            facts.witness,
            policy,
            QuotaApplyContext {
                request: witness.context(),
                grant,
                confirmed_source_hash: operation.intent.source_after.clone(),
            },
        )
        .await?;
        let running = P::sample(owner)?;
        let actual = P::facts(&running);
        actual.verify(facts.witness.owner_id, QuotaAmount(revision))?;
        if !P::has_policy(&running, &policy) {
            return Err(WebError::ServiceUnavailable);
        }
        actual.witness
    };
    operation.advance(Applied, Some(applied)).await?;
    Ok(operation.receipt().clone())
}

/// Recover only the before or after image of the durable intent under the same file writer.
enum FileWork<P: GlobalQuotaPatch> {
    NeedsWrite(PreparedQuotaPolicy<P>),
    AlreadySaved(QuotaFileWriter),
    Conflict,
}

fn resume_file<P: GlobalQuotaPatch>(
    writer: QuotaFileWriter,
    intent: &QuotaIntent<P>,
    already_committed: bool,
) -> WebResult<FileWork<P>> {
    if writer.source_id() != intent.source_id {
        return Ok(FileWork::Conflict);
    }
    let hash = writer.source_hash()?;
    if hash.as_deref() == Some(intent.source_after.as_str()) {
        let policy = writer.confirm_persisted::<P>(&intent.source_after)?;
        if policy == intent.desired {
            return Ok(FileWork::AlreadySaved(writer));
        }
        return Ok(FileWork::Conflict);
    }
    if already_committed || hash != intent.edit.expected_source_hash {
        return Ok(FileWork::Conflict);
    }
    let prepared = writer.prepare(hash.as_deref(), intent.edit.patch)?;
    if prepared.after_hash() == intent.source_after
        && prepared.current() == intent.previous
        && prepared.desired() == intent.desired
    {
        return Ok(FileWork::NeedsWrite(prepared));
    }
    Ok(FileWork::Conflict)
}

async fn persist<P: GlobalQuotaPatch>(
    native: &RequestArrival,
    witness: &RequestInput<()>,
    authority: &dyn AuthenticationAuthority,
    principal: &AuthenticatedPrincipal,
    operation: &mut QuotaChange<P>,
    prepared: PreparedQuotaPolicy<P>,
) -> WebResult<Option<QuotaFileWriter>> {
    let grant = match current_grant(authority, principal, &configure_permission()).await {
        Ok(grant) => grant,
        Err(error @ (WebError::Unauthorized | WebError::Forbidden(_))) => {
            operation.advance(PermissionRevoked, None).await?;
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let result = native
        .blocking(witness.context(), prepared, move |prepared| {
            prepared.persist(|| grant.check()).map_err(WebError::from)
        })
        .await;
    match result {
        Ok(writer) => Ok(Some(writer)),
        Err(error @ (WebError::Unauthorized | WebError::Forbidden(_))) => {
            operation.advance(PermissionRevoked, None).await?;
            Err(error)
        }
        Err(error) => {
            let operation_id = operation.receipt().operation_id;
            tracing::warn!(%operation_id, %error, "Quota configuration persistence needs recovery");
            if operation.receipt().phase == Prepared {
                operation.advance(RecoveryRequired, None).await?;
            }
            Ok(None)
        }
    }
}

fn missing_change() -> WebError {
    WebError::NotFound("resource quota change".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_common::settings::resource_quotas::configuration;
    use ng_gateway_domain::{
        domain::resource_quota::{ExtensionStoreQuotaPatch, QuotaEdit},
        settings::Settings,
    };
    use std::{error::Error, fs};

    /// Recovery distinguishes expected disk content before and after a possible crash.
    #[test]
    fn original_file_recovery_never_overwrites_an_unrelated_edit() -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("gateway.toml");
        fs::write(
            &path,
            "[general.northward.extension_store]\nmax_pending = 7\n",
        )?;
        let settings = Settings::new(path.to_string_lossy().into_owned())?;
        let patch = ExtensionStoreQuotaPatch {
            max_pending: Some(QuotaAmount(12)),
            ..Default::default()
        };
        let before = configuration::<ExtensionStoreQuotaPatch>(&settings)?.source_hash;
        let prepared = QuotaFileWriter::open(&settings)?.prepare(before.as_deref(), patch)?;
        let intent = QuotaIntent {
            source_id: prepared.source_id(),
            source_after: prepared.after_hash().into(),
            edit: QuotaEdit {
                expected_source_hash: before,
                expected_owner_id: Uuid::new_v4(),
                expected_policy_revision: QuotaAmount(1),
                patch,
            },
            previous: prepared.current(),
            desired: prepared.desired(),
        };
        drop(prepared);
        let FileWork::NeedsWrite(prepared) =
            resume_file(QuotaFileWriter::open(&settings)?, &intent, false)?
        else {
            return Err(
                "an interrupted prepare with matching original file must be retryable".into(),
            );
        };
        drop(prepared.persist(|| Ok(()))?);
        assert!(matches!(
            resume_file(QuotaFileWriter::open(&settings)?, &intent, false)?,
            FileWork::AlreadySaved(_)
        ));
        let foreign = "[general.northward.extension_store]\nmax_pending = 13\n";
        fs::write(&path, foreign)?;
        assert!(matches!(
            resume_file(QuotaFileWriter::open(&settings)?, &intent, true)?,
            FileWork::Conflict
        ));
        assert_eq!(fs::read_to_string(path)?, foreign);
        Ok(())
    }
}
