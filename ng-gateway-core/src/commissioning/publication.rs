//! Approval is a single scoped confirmation, never a second account or a device call.

use super::{CommissioningService, Right};
use crate::configuration::commissioning::{Approved, ApprovedEdit};
use chrono::Utc;
use ng_gateway_domain::{
    authentication::Permission,
    domain::{
        commissioning::{
            iec61850::WorksheetOrigin,
            invalid,
            publication::{
                AuthorizedReceipt, ChangeId, Confirmation, EvidenceAccess, IntentDigest, Receipt,
                ReviewContext,
            },
            Authority, DraftVersion,
        },
        configuration::{
            edit::Operation as EditOperation, ConfigurationChange, ConfigurationState,
        },
    },
    enums::common::{EntityType, Operation, Status},
    error::{
        auth::AuthError, engineering::EngineeringError, material::MaterialError, NGError, NGResult,
    },
    ports::commissioning::{Candidate, Operator},
    web::input::RequestInput,
    SouthwardManager,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

impl CommissioningService {
    /// The publishing scope is independent of permission to change a resource.
    /// These rights are re-evaluated on the stored command, not on UI labels.
    pub(super) async fn authorize_edit(
        &self,
        actor: &Operator,
        access: Authority,
        change: &ConfigurationChange,
    ) -> NGResult<()> {
        let resource = EditOperation::from(change).permission();
        let required = if matches!(change,ConfigurationChange::CreateChannel(channel) if channel.status==Status::Enabled)
        {
            Permission::All(vec![
                resource,
                Permission::operation(EntityType::Channel, Operation::Write, "channel:write"),
            ])
        } else {
            resource
        };
        let principal = &actor.principal;
        let decision = self
            .authentication
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &required,
            )
            .await?;
        if !decision.allowed
            || decision.credential_generation != principal.credential_generation
            || decision.policy_revision != access.policy_revision
        {
            return Err(AuthError::Forbidden.into());
        }
        Ok(())
    }

    /// Compile from the current database and the verified in-memory registration.
    pub(super) async fn build_review(
        &self,
        access: Authority,
        version: DraftVersion,
    ) -> NGResult<(ReviewContext, Candidate)> {
        let draft = self.editable(access, version).await?;
        let driver_id = match draft.channel_id {
            Some(_) => {
                self.store
                    .channel_scope(access, version, false)
                    .await?
                    .driver_id
            }
            None => {
                draft
                    .target
                    .channel
                    .as_ref()
                    .ok_or_else(|| invalid("provide the proposed channel before review"))?
                    .driver_id
            }
        };
        let context = self.coordinator.review_context(
            access,
            version,
            self.boot,
            driver_id,
            draft.channel_id,
        )?;
        let project = if draft.engineering.is_some() {
            let stored = self
                .store
                .engineering(access, version, WorksheetOrigin::Draft, &self.budget)
                .await?
                .ok_or_else(|| invalid("the engineering plan was detached"))?;
            let deadline = access.deadline.ok_or(EngineeringError::Deadline)?;
            Some(
                self.engineering
                    .recompile_project(stored, Arc::clone(&self.coordinator), deadline)
                    .await?,
            )
        } else {
            None
        };
        let prepared = self
            .store
            .prepare(context.clone(), self.budget.clone(), project)
            .await?;
        if prepared.preview.impact.history_original {
            let channel = draft
                .channel_id
                .ok_or_else(|| invalid("missing historical channel"))?;
            let revision = prepared
                .preview
                .impact
                .restored_from
                .ok_or_else(|| invalid("missing historical revision"))?;
            self.engineering
                .verify_publication_originals(
                    channel,
                    u64::try_from(revision)?,
                    access.deadline.ok_or(EngineeringError::Deadline)?,
                )
                .await?;
        }
        Ok((context, prepared))
    }

    /// The caller may have lost an HTTP response after COMMIT. Never re-run a known submission.
    pub(super) async fn authorize_result(
        &self,
        actor: &Operator,
        access: Authority,
        mut receipt: Receipt,
    ) -> NGResult<AuthorizedReceipt> {
        let specific = self
            .access(actor, receipt.edit.map_or(Right::Publish, Right::Maintain))
            .await?;
        if specific.policy_revision != access.policy_revision || specific.session != access.session
        {
            return Err(AuthError::Forbidden.into());
        }
        let evidence =
            if receipt.edit.is_some() && !self.permitted(actor, access, Right::Publish).await? {
                EvidenceAccess::Summary
            } else if self.permitted(actor, access, Right::Verify).await? {
                EvidenceAccess::Readback
            } else {
                EvidenceAccess::Samples
            };
        for channel in &mut receipt.channels {
            if let (Some(desired), Some(stored)) = (channel.desired, channel.state) {
                let revision = desired
                    .try_into()
                    .map_err(|_| EngineeringError::Integrity("invalid channel revision"))?;
                let state = self
                    .southward
                    .activation_state(channel.channel_id, revision, stored);
                if state == ConfigurationState::Blocked && stored != state {
                    channel.diagnostic = Some(ConfigurationState::UNPUBLISHED.into());
                }
                channel.state = Some(state);
            }
        }
        Ok(AuthorizedReceipt { receipt, evidence })
    }

    async fn replay(
        &self,
        actor: &Operator,
        access: Authority,
        id: ChangeId,
        digest: IntentDigest,
    ) -> NGResult<Option<AuthorizedReceipt>> {
        let Some(saved) = self.store.receipt(access, id).await? else {
            return Ok(None);
        };
        let receipt = self.authorize_result(actor, access, saved).await?;
        if receipt.receipt.intent_digest != digest {
            return Err(NGError::ConfigurationConflict(
                "change_id was already used for a different confirmation".into(),
            ));
        }
        Ok(Some(receipt))
    }

    pub(super) async fn confirm(
        &self,
        actor: Operator,
        input: RequestInput<()>,
        confirmation: Confirmation,
    ) -> NGResult<AuthorizedReceipt> {
        let access = self.access(&actor, Right::Change).await?;
        if confirmation.confirmed_reconnect_channels.len() > 128 {
            return Err(invalid(
                "expected one explicit change, preview and reconnect scope",
            ));
        }
        let id = confirmation.change_id;
        let digest = IntentDigest(Sha256::digest(serde_json::to_vec(&confirmation)?).into());
        if let Some(receipt) = self.replay(&actor, access, id, digest).await? {
            return Ok(receipt);
        }
        let version = confirmation.version;
        let guard = self.registry.lock().await.claim(version.draft_id)?;
        let permit = Arc::clone(&self.jobs)
            .try_acquire_owned()
            .map_err(|_| EngineeringError::Capacity("commissioning tasks"))?;
        if let Some(edit) = self
            .store
            .pending_edit(access, version, &self.budget)
            .await?
        {
            self.authorize_edit(&actor, access, &edit.intent.change)
                .await?;
            if edit.review.impact.controls != 0
                && self.access(&actor, Right::Access).await?.policy_revision
                    != access.policy_revision
            {
                return Err(NGError::ConfigurationConflict(
                    "control publication authority changed".into(),
                ));
            }
            let submission =
                edit.approve(access, confirmation, digest, Utc::now().timestamp_millis())?;
            let result = self
                .coordinator
                .apply(input.map(|()| ApprovedEdit {
                    command: submission,
                    _claim: guard,
                    _permit: permit,
                }))
                .await
                .into_parts();
            let updated = self.access(&actor, Right::Change).await?;
            if let Some(receipt) = self.replay(&actor, updated, id, digest).await? {
                return Ok(receipt);
            }
            result.value?;
            return Err(EngineeringError::Integrity("committed edit receipt missing").into());
        }
        let publishing = self.access(&actor, Right::Publish).await?;
        if publishing.policy_revision != access.policy_revision {
            return Err(AuthError::Forbidden.into());
        }
        let preview = self.store.preview(access, version).await?;
        preview.check(&confirmation, Utc::now().timestamp_millis())?;
        let (context, candidate) = self.build_review(access, version).await?;
        preview.verify_rebuild(&candidate.preview)?;
        if preview.impact.control_targets != 0 {
            let controls = self.access(&actor, Right::Controls).await?;
            if controls.policy_revision != access.policy_revision {
                return Err(NGError::ConfigurationConflict(
                    "control publication authority changed".into(),
                ));
            }
        }
        let approved = Approved {
            context,
            candidate,
            confirmation,
            intent_digest: digest,
            _draft: guard,
            _permit: permit,
        };
        let result = self
            .coordinator
            .commission(input.map(|()| approved))
            .await
            .into_parts();
        // Re-read only this original intent after a concurrent completion. Authentication and
        // the original policy proof remain mandatory even if the previous HTTP response was lost.
        let updated = self.access(&actor, Right::Publish).await?;
        if let Some(receipt) = self.replay(&actor, updated, id, digest).await? {
            self.release_pages(updated).await;
            return Ok(receipt);
        }
        result.value.map_err(|err| match err {
            NGError::DataAdmission => EngineeringError::Capacity("configuration admission").into(),
            NGError::Material(MaterialError::Capacity(_)) => {
                EngineeringError::Capacity("compiled configuration materials").into()
            }
            other => other,
        })?;
        Err(EngineeringError::Integrity("committed change receipt missing").into())
    }
}
