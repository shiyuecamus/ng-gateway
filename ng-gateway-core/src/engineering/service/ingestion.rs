//! Upload authorization, immutable original publication and the durable commit fence.

use super::{EngineeringService, Job, SourceCommit, SourceOwner};
use crate::engineering::{capture, input::Source, validator::SchemaValidator};
use bytes::Bytes;
use chrono::Utc;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthorizationDecision, Permission},
    domain::{
        engineering::{AssetInfo, AssetSource},
        ied_contract::CapturedDeclarations,
    },
    error::{auth::AuthError, engineering::EngineeringError, NGError, NGResult},
    ports::engineering_publication::{
        AssetCommit, CaptureBinding, CaptureCommitFence, CaptureWrite, CaptureWriteRuntime,
    },
    rbac,
};
use ng_gateway_sdk::engineering::{CapturedDeclarationProvenance, NsdRole};
use ng_gateway_xsd::dialect::Dialect;
use std::sync::Arc;
use tokio::time::{timeout_at, Instant};
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// The writer may observe permanent revocation, but must never reopen a
/// pathname or invoke a schema worker from inside the transaction.
struct ValidatedBinding {
    schema: Arc<SchemaValidator>,
    acquisition: Option<Arc<dyn CaptureBinding>>,
}

impl CaptureBinding for ValidatedBinding {
    fn check_runtime(&self) -> NGResult<()> {
        if let Some(acquisition) = &self.acquisition {
            acquisition.check_runtime()?;
        }
        if let Some(reason) = self.schema.unavailable_reason() {
            return Err(EngineeringError::ValidatorUnavailable(reason.to_owned()).into());
        }
        Ok(())
    }
}

struct AssetCommitRuntime<'a> {
    service: &'a EngineeringService,
    binding: Option<Arc<dyn CaptureBinding>>,
    cancelled: &'a CancellationToken,
    deadline: Instant,
}

impl CaptureWriteRuntime for AssetCommitRuntime<'_> {
    fn fence(&self) -> CaptureCommitFence {
        CaptureCommitFence {
            stopping: Arc::clone(&self.service.stopping),
            cancelled: self.cancelled.clone(),
            deadline: self.deadline,
            binding: self.binding.clone(),
        }
    }
    fn check(&self) -> NGResult<()> {
        self.service
            .check(self.cancelled, self.deadline)
            .map_err(Into::into)
    }

    fn check_binding(&self) -> NGResult<()> {
        if let Some(binding) = &self.binding {
            binding.check_runtime()?;
        }
        Ok(())
    }

    fn compare_declarations(
        &self,
        current: &CapturedDeclarations,
        expected: &CapturedDeclarationProvenance,
    ) -> NGResult<()> {
        if CapturedDeclarationProvenance::try_from(capture::DeclarationFacts(current))? != *expected
        {
            return Err(NGError::ConfigurationConflict(
                "captured documentary declarations changed before source commit".into(),
            ));
        }
        Ok(())
    }
}

impl EngineeringService {
    pub(super) async fn store_document(
        &self,
        mut job: Job,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<AssetInfo> {
        let limits = self.limits();
        let source = job
            .blocking(&self.runtime, &self.original, (), move |_| {
                Source::document(Bytes::from(bytes), limits)
            })
            .await?
            .0?;
        let info = self
            .commit_upload(
                &mut job,
                SourceOwner {
                    source,
                    _model: None,
                    _source_admission: None,
                },
                &principal,
                cancelled,
                deadline,
            )
            .await?;
        drop(job);
        Ok(info)
    }

    pub(super) async fn store_scl(
        &self,
        mut job: Job,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<AssetInfo> {
        let reservation = self.reserve_model(self.settings.max_model_bytes)?;
        let limits = self.limits();
        let (source, reservation) = job
            .blocking(&self.runtime, &self.original, reservation, move |_| {
                Source::parse_scl(Bytes::from(bytes), limits)
            })
            .await?;
        let source = source?;
        self.check(cancelled, deadline)?;
        let validator = self.validator()?;
        validator
            .validate(
                Dialect::Scl(
                    source
                        .scl_input()
                        .ok_or(EngineeringError::Integrity("SCL import has no XML profile"))?
                        .0,
                ),
                source.original.clone(),
                limits.max_input_bytes,
                cancelled,
                deadline,
            )
            .await?;
        let (source, model) = self.compile(&mut job, source, reservation).await?;
        let info = self
            .commit_upload(&mut job, source, &principal, cancelled, deadline)
            .await?;
        self.cache_graph(&info, model)?;
        drop(job);
        Ok(info)
    }

    pub(super) async fn store_namespace(
        &self,
        mut job: Job,
        role: NsdRole,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<AssetInfo> {
        let reservation = self.reserve_model(self.settings.max_model_bytes)?;
        let (source, model) = self
            .namespace_source(
                &mut job,
                (Bytes::from(bytes), reservation),
                role,
                self.settings.max_input_bytes,
                cancelled,
                deadline,
            )
            .await?;
        let info = self
            .commit_upload(&mut job, source, &principal, cancelled, deadline)
            .await?;
        self.cache_graph(&info, model)?;
        drop(job);
        Ok(info)
    }

    /// Recheck the caller after parsing or compilation. Only a fresh authorization
    /// may reach the common original-file and catalog publication fence.
    async fn commit_upload(
        &self,
        job: &mut Job,
        source: SourceOwner,
        principal: &AuthenticatedPrincipal,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<AssetInfo> {
        self.check(cancelled, deadline)?;
        let decision = timeout_at(deadline, self.authorize_import(principal))
            .await
            .map_err(|_| EngineeringError::Deadline)??;
        self.persist(
            job,
            source,
            cancelled,
            deadline,
            SourceCommit {
                principal,
                policy_revision: decision.policy_revision,
                binding: None,
            },
        )
        .await
    }

    pub(super) async fn authorize_import(
        &self,
        principal: &AuthenticatedPrincipal,
    ) -> NGResult<AuthorizationDecision> {
        let decision = self
            .authentication
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &Permission::Any(vec![
                    Permission::AnyRole(vec![rbac::SYSTEM_ADMIN_ROLE_CODE.into()]),
                    Permission::Scope("engineering:write".into()),
                ]),
            )
            .await?;
        if !decision.allowed || decision.credential_generation != principal.credential_generation {
            return Err(AuthError::Forbidden.into());
        }
        Ok(decision)
    }

    pub(super) async fn persist(
        &self,
        job: &mut Job,
        input: SourceOwner,
        cancelled: &CancellationToken,
        deadline: Instant,
        evidence: SourceCommit<'_>,
    ) -> NGResult<AssetInfo> {
        let publication = Arc::clone(&self.publication).lock_owned().await;
        let source = input.as_ref();
        let metadata = source.metadata();
        self.check(cancelled, deadline)?;
        let schema = if matches!(metadata, AssetSource::Scl { .. } | AssetSource::Nsd { .. }) {
            let schema = self.validator()?;
            schema.check_authority(&cancelled.into(), deadline).await?;
            Some(schema)
        } else {
            None
        };
        let binding = if let Some(schema) = schema {
            Some(Arc::new(ValidatedBinding {
                schema: Arc::clone(schema),
                acquisition: evidence.binding.clone(),
            }) as Arc<dyn CaptureBinding>)
        } else {
            evidence.binding.clone()
        };
        let runtime = AssetCommitRuntime {
            service: self,
            binding,
            cancelled,
            deadline,
        };
        runtime.check_binding()?;
        let write = CaptureWrite {
            principal: evidence.principal,
            policy_revision: evidence.policy_revision,
            declaration_max_bytes: evidence
                .binding
                .as_ref()
                .map(|_| self.settings.max_browse_bytes),
        };
        if let Some(info) = self.asset_reader.get(source.digest).await? {
            if info.size_bytes != source.original.len() as u64 || info.source != metadata {
                return Err(EngineeringError::Integrity(
                    "catalog metadata differs from validated original source",
                )
                .into());
            }
            drop(input);
            self.verify_original(job, &info, cancelled, deadline)
                .await?;
            if let Some(schema) = schema {
                schema.check_authority(&cancelled.into(), deadline).await?;
            }
            self.capture_store
                .verify_existing(&metadata, &write, &runtime)
                .await?;
            if !self.quota.asset_observation_available() {
                if let Err(error) = self.refresh_asset_usage().await {
                    debug!(%error, "engineering asset quota observation remains unavailable");
                }
            }
            return Ok(info);
        }
        let (count, bytes) = self.refresh_asset_usage().await?;
        if count >= self.settings.max_assets as u64 {
            self.quota.refuse_asset_count();
            return Err(
                EngineeringError::Capacity("durable engineering source count/bytes").into(),
            );
        }
        let Some(after_bytes) = bytes
            .checked_add(source.original.len() as u64)
            .filter(|total| *total <= self.settings.max_asset_bytes)
        else {
            self.quota.refuse_asset_bytes();
            return Err(
                EngineeringError::Capacity("durable engineering source count/bytes").into(),
            );
        };
        let info = AssetInfo {
            digest: source.digest,
            size_bytes: source.original.len() as u64,
            source: metadata,
            imported_by: format!("user:{}", evidence.principal.user_id),
            created_at: Utc::now(),
        };
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let (published, publication) = job
            .blocking(&self.runtime, &self.original, publication, move |_| {
                assets.publish(input.as_ref())
            })
            .await?;
        published?;
        let digest = info.digest;
        // Publishing and syncing the immutable original may take time.
        // Recheck the image outside SQLite. On refusal the file has no
        // catalog owner, so it needs the same cleanup as a known rollback.
        let authorized = match schema {
            Some(schema) => schema.check_authority(&cancelled.into(), deadline).await,
            None => Ok(()),
        };
        let outcome = match authorized {
            Ok(()) => {
                self.capture_store
                    .record_new(info, &write, &runtime)
                    .await?
            }
            Err(error) => AssetCommit::RolledBack(error.into()),
        };
        match outcome {
            AssetCommit::Committed(info) => {
                self.quota.observe_assets(count + 1, after_bytes);
                drop(publication);
                Ok(info)
            }
            AssetCommit::Uncertain(error) => {
                self.quota.invalidate_asset_observation();
                Err(error)
            }
            AssetCommit::RolledBack(error) => {
                let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
                let (cleaned, publication) = job
                    .blocking(&self.runtime, &self.original, publication, move |_| {
                        assets.remove_orphan(digest)
                    })
                    .await?;
                cleaned?;
                drop(publication);
                Err(error)
            }
        }
    }

    /// Observe durable use under the same publication owner that admits new catalog rows.
    async fn refresh_asset_usage(&self) -> Result<(u64, u64), EngineeringError> {
        let (count, bytes) = self
            .asset_reader
            .usage()
            .await
            .inspect_err(|_| self.quota.invalidate_asset_observation())?;
        self.quota.observe_assets(count, bytes);
        Ok((count, bytes))
    }
}
