//! Original-byte checks, native compilation and the SDK source boundary.

use super::{EngineeringService, Job, Reply, Work};
use crate::engineering::{input::Source, observed, quota_meter::EngineeringPermit};
use async_trait::async_trait;
use bytes::Bytes;
use ng_engineering_iec61850::mms_replay;
use ng_gateway_domain::{
    domain::{
        engineering::{AssetInfo, AssetSource},
        ied_contract::CapturedDeclarations,
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    settings::EngineeringAssetQuotaLimits,
};
use ng_gateway_runtime::{admission::ByteLease, allocation::BackingOwner};
use ng_gateway_sdk::{
    engineering::{
        declarations::{IedContract, MAX_CONTRACT_BYTES},
        model_input::{ModelBounds, ModelInput},
        AssetDigest, CapturedDeclarationProvenance, Compilation, CompilationOutput, CompileContext,
        Compiled, DeclarationSource, Original, Originals, Provenance, ReadContext,
    },
    error::{DriverError, DriverResult},
    ffi::abi::{NgNsdParseLimits, NgSclParseLimits},
};
use ng_gateway_xsd::dialect::Dialect;
use ng_proto_iec61850::{
    nsd::{schema::Format, Limits as NsdLimits},
    scl::Limits,
};
use std::{
    collections::BTreeSet,
    mem,
    sync::Arc,
    time::{Duration, Instant as TimeInstant},
};
use tokio::time::Instant;
use tokio_util::{context::TokioContext, sync::CancellationToken};

impl EngineeringService {
    pub(super) async fn compile_native(
        &self,
        mut job: Job,
        compiler: Box<dyn Compilation>,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<DriverResult<Arc<CompilationOutput>>> {
        let bytes = compiler.max_bytes();
        let work = compiler.max_work();
        let overhead = mem::size_of::<CompilationOutput>()
            + 2 * mem::size_of::<usize>()
            + mem::size_of::<BackingOwner<EngineeringPermit, ByteLease>>();
        if bytes == 0 || bytes > self.settings.max_model_bytes {
            self.quota.refuse_model_envelope();
            return Err(
                EngineeringError::Capacity("native source compilation envelope/work").into(),
            );
        }
        if work == 0 || work > self.settings.max_source_work {
            return Err(
                EngineeringError::Capacity("native source compilation envelope/work").into(),
            );
        }
        let reservation = self.reserve_model(bytes)?;
        let storage = self
            .original
            .reserve(overhead)
            .ok_or(EngineeringError::Capacity(
                "native source result control bytes",
            ))?;
        let cancellation = cancelled.clone();
        // Input graphs and construction bytes belong to the actual CPU task.
        // The actual native packet retains the logical count even after supervisor loss.
        let result = job
            .blocking(
                &self.runtime,
                &self.original,
                (Some(reservation), Some(storage)),
                move |reservation| {
                    let cancelled = || cancellation.is_cancelled();
                    let context = CompileContext::new(deadline.into_std(), bytes, work, &cancelled);
                    context.check()?;
                    let value = compiler.execute(context)?;
                    if value.retained_bytes == 0 || value.retained_bytes > bytes {
                        return Err(DriverError::ResourceExhausted {
                            resource: "native source compiler returned an unadmitted value".into(),
                        });
                    }
                    let retained_bytes = value.retained_bytes;
                    let (model, storage) = reservation;
                    let mut model = model.take().ok_or_else(|| {
                        DriverError::ExecutionError(
                            "native compilation reservation is absent".into(),
                        )
                    })?;
                    let retained = model.split(retained_bytes).ok_or_else(|| {
                        DriverError::ExecutionError(
                            "native source result admission cannot be retained".into(),
                        )
                    })?;
                    let storage = storage.take().ok_or_else(|| {
                        DriverError::ExecutionError(
                            "native compilation result storage is absent".into(),
                        )
                    })?;
                    Ok(Arc::new(CompilationOutput::new(
                        value.value,
                        retained_bytes,
                        Box::new(BackingOwner::new(retained, storage)),
                    )))
                },
            )
            .await?
            .0;
        self.check(cancelled, deadline)?;
        drop(job);
        Ok(result)
    }

    pub(super) async fn read_original_bytes(
        &self,
        job: &mut Job,
        info: AssetInfo,
        max_bytes: usize,
    ) -> NGResult<(AssetSource, Bytes)> {
        if info.size_bytes > max_bytes as u64 {
            return Err(EngineeringError::Capacity("requested original source bytes").into());
        }
        let output = Arc::clone(&self.outputs)
            .try_acquire_many_owned(
                u32::try_from(info.size_bytes)
                    .ok()
                    .ok_or(EngineeringError::Integrity("download length overflow"))?,
            )
            .map_err(|_| EngineeringError::Capacity("retained original download bytes"))?;
        let store = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let source = info.source.clone();
        let bytes = job
            .blocking(&self.runtime, &self.original, Some(output), move |output| {
                let bytes = store.read(&info)?;
                let output = output.take().ok_or(EngineeringError::Integrity(
                    "original output reservation is absent",
                ))?;
                Ok::<_, EngineeringError>(Bytes::from_owner(BackingOwner::new(
                    bytes.into_boxed_slice(),
                    output,
                )))
            })
            .await?
            .0?;
        Ok((source, bytes))
    }

    pub(super) async fn verified_model_input(
        &self,
        job: &mut Job,
        digest: AssetDigest,
        max_bytes: usize,
        max_model_bytes: usize,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<ModelInput> {
        let info = self.info(digest).await?;
        if self.settings.max_model_bytes > max_model_bytes || info.size_bytes > max_bytes as u64 {
            return Err(
                EngineeringError::Capacity("requested source original/model bounds").into(),
            );
        }
        if matches!(
            info.source,
            AssetSource::DraftMms { .. } | AssetSource::Mms { .. }
        ) {
            return self
                .verified_mms_input(job, info, max_bytes, cancelled, deadline)
                .await;
        }
        if !matches!(
            info.source,
            AssetSource::Scl { .. } | AssetSource::Nsd { .. }
        ) {
            return Err(EngineeringError::InvalidInput(
                "source does not have a model parser".into(),
            )
            .into());
        }
        let (metadata, original) = self.read_original_bytes(job, info, max_bytes).await?;
        if let AssetSource::Nsd { schema, .. } = &metadata {
            let format = Format::ALL
                .into_iter()
                .find(|format| format.identifier() == schema.as_str())
                .ok_or(EngineeringError::Integrity(
                    "committed NSD schema is unknown",
                ))?;
            self.check(cancelled, deadline)?;
            self.validator()?
                .validate(
                    Dialect::Nsd(format),
                    original.clone(),
                    EngineeringAssetQuotaLimits::MAX_INPUT_BYTES,
                    cancelled,
                    deadline,
                )
                .await?;
            self.check(cancelled, deadline)?;
            let limits = NsdLimits {
                max_input_bytes: original.len(),
                max_work: self.settings.max_source_work,
                max_bytes: self.settings.max_model_bytes,
                ..NsdLimits::default()
            };
            return Ok(ModelInput {
                source: Original::new(digest, source_provenance(metadata)?, original),
                declarations: DeclarationSource::NotApplicable,
                bounds: ModelBounds::Nsd(NgNsdParseLimits {
                    max_input_bytes: limits.max_input_bytes as u64,
                    max_work: limits.max_work as u64,
                    max_nodes: limits.max_nodes as u64,
                    max_depth: limits.max_depth as u64,
                    max_bytes: limits.max_bytes as u64,
                }),
            });
        }
        let normalization_limit = EngineeringAssetQuotaLimits::MAX_INPUT_BYTES;
        let mut limits = self.limits();
        let parse_limits = Limits {
            max_input_bytes: normalization_limit,
            ..limits
        };
        let scratch = self.reserve_model(self.settings.max_model_bytes)?;
        let parsing = original.clone();
        let (source, scratch) = job
            .blocking(&self.runtime, &self.original, scratch, move |_| {
                Source::reload(parsing, &metadata, parse_limits)
            })
            .await?;
        let source = source?;
        self.check(cancelled, deadline)?;
        let (profile, parser_input) = source.scl_input().ok_or(EngineeringError::Integrity(
            "SCL original lost its parsed profile",
        ))?;
        limits.max_input_bytes = parser_input.len();
        self.validator()?
            .validate(
                Dialect::Scl(profile),
                original.clone(),
                normalization_limit,
                cancelled,
                deadline,
            )
            .await?;
        let provenance = source_provenance(source.metadata())?;
        drop(source);
        drop(scratch);
        self.check(cancelled, deadline)?;
        let limits = NgSclParseLimits {
            max_input_bytes: limits.max_input_bytes as u64,
            max_events: limits.max_events as u64,
            max_xml_nodes: limits.max_xml_nodes as u64,
            max_xml_depth: limits.max_xml_depth as u64,
            max_token_bytes: limits.max_token_bytes as u64,
            max_attributes_per_node: limits.max_attributes_per_node as u64,
            max_decoded_bytes: limits.max_decoded_bytes as u64,
            max_namespace_work: limits.max_namespace_work as u64,
            max_reference_work: limits.max_reference_work as u64,
            max_model_nodes: limits.max_model_nodes as u64,
            max_model_bytes: limits.max_model_bytes as u64,
            max_type_depth: limits.max_type_depth as u64,
            max_expanded_elements: limits.max_expanded_elements as u64,
        };
        Ok(ModelInput {
            source: Original::new(digest, provenance, original),
            declarations: DeclarationSource::NotApplicable,
            bounds: ModelBounds::Scl {
                normalization_limit,
                limits,
            },
        })
    }

    /// Establish capture authority and documentary provenance before exposing original MMS bytes.
    async fn verified_mms_input(
        &self,
        job: &mut Job,
        info: AssetInfo,
        max_bytes: usize,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<ModelInput> {
        let digest = info.digest;
        let (metadata, original) = self
            .read_original_bytes(job, info.clone(), max_bytes)
            .await?;
        self.check(cancelled, deadline)?;
        let provenance = source_provenance(metadata.clone())?;
        let maximum = self.settings.max_model_bytes;
        mms_replay::archive_scratch(maximum, original.len()).map_err(observed::replay_error)?;
        let declarations = match &metadata {
            AssetSource::Mms {
                declarations: CapturedDeclarationProvenance::Published { .. },
                ..
            } => {
                self.native_declarations(job, &info, Some(original.clone()), cancelled, deadline)
                    .await?
            }
            AssetSource::DraftMms { .. }
            | AssetSource::Mms {
                declarations: CapturedDeclarationProvenance::Unrecorded {},
                ..
            } => {
                let scratch = self.reserve_model(maximum)?;
                let parsing = original.clone();
                let (claims, scratch) = job
                    .blocking(&self.runtime, &self.original, scratch, move |_| {
                        observed::captured_declarations(&parsing, &metadata, maximum)
                    })
                    .await?;
                if !matches!(claims?, CapturedDeclarations::Unrecorded {}) {
                    return Err(
                        EngineeringError::Integrity("unexpected captured declarations").into(),
                    );
                }
                drop(scratch);
                DeclarationSource::Unrecorded
            }
            _ => return Err(EngineeringError::Integrity("MMS original role changed").into()),
        };
        self.check(cancelled, deadline)?;
        Ok(ModelInput {
            source: Original::new(digest, provenance, original),
            bounds: ModelBounds::Mms { max_bytes: maximum },
            declarations,
        })
    }

    /// Native preparation reads only the exact historical snapshot in the verified MMS original.
    /// Original+archive scratch and retained contract have independent shared host admissions.
    pub(super) async fn native_declarations(
        &self,
        job: &mut Job,
        info: &AssetInfo,
        original: Option<Bytes>,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<DeclarationSource> {
        self.check(cancelled, deadline)?;
        let snapshot_digest = match &info.source {
            AssetSource::Mms {
                declarations: CapturedDeclarationProvenance::Published { snapshot_digest },
                ..
            } => *snapshot_digest,
            AssetSource::DraftMms { .. }
            | AssetSource::Mms {
                declarations: CapturedDeclarationProvenance::Unrecorded {},
                ..
            } => return Ok(DeclarationSource::Unrecorded),
            _ => return Ok(DeclarationSource::NotApplicable),
        };
        let maximum = self.settings.max_source_bytes;
        if info
            .size_bytes
            .checked_mul(4)
            .is_none_or(|value| value > maximum as u64)
        {
            return Err(EngineeringError::Capacity(
                "native captured declarations original/archive scratch",
            )
            .into());
        }
        let scratch =
            Arc::clone(&self.source_scratch)
                .try_acquire_many_owned(u32::try_from(maximum).map_err(|_| {
                    EngineeringError::Capacity("native declaration scratch overflow")
                })?)
                .map_err(|_| EngineeringError::Capacity("native declaration scratch admission"))?;
        let retention = Arc::clone(&self.source_outputs)
            .try_acquire_many_owned(
                u32::try_from(MAX_CONTRACT_BYTES.checked_mul(2).ok_or(
                    EngineeringError::Capacity("native declaration retention overflow"),
                )?)
                .map_err(|_| EngineeringError::Capacity("native declaration retention overflow"))?,
            )
            .map_err(|_| EngineeringError::Capacity("retained native declaration output"))?;
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let metadata = info.clone();
        let parse_cancelled = cancelled.clone();
        let (claims, (scratch, mut retention)) = job
            .blocking(
                &self.runtime,
                &self.original,
                (scratch, retention),
                move |_| {
                    if parse_cancelled.is_cancelled() {
                        return Err(EngineeringError::Stopping.into());
                    }
                    if Instant::now() >= deadline {
                        return Err(EngineeringError::Deadline.into());
                    }
                    let original = match original {
                        Some(original) => original,
                        None => Bytes::from(assets.read(&metadata)?),
                    };
                    let value =
                        observed::captured_declarations(
                            &original,
                            &metadata.source,
                            maximum.checked_sub(original.len()).ok_or(
                                EngineeringError::Capacity("native captured original scratch"),
                            )?,
                        )?;
                    if parse_cancelled.is_cancelled() {
                        return Err(EngineeringError::Stopping.into());
                    }
                    if Instant::now() >= deadline {
                        return Err(EngineeringError::Deadline.into());
                    }
                    Ok::<_, NGError>(value)
                },
            )
            .await?;
        let claims = claims?;
        self.check(cancelled, deadline)?;
        self.verify_capture_documents(job, &claims, cancelled, deadline)
            .await?;
        let CapturedDeclarations::Published { snapshot } = claims else {
            return Err(EngineeringError::Integrity(
                "native declaration snapshot contradicts capture provenance",
            )
            .into());
        };
        let contract = snapshot.contract;
        let reserved = contract
            .retained_bytes()?
            .checked_add(
                mem::size_of::<Compiled<IedContract>>()
                    + mem::size_of::<EngineeringPermit>()
                    + 2 * mem::size_of::<usize>(),
            )
            .ok_or(EngineeringError::Capacity(
                "native declaration complete owner bytes",
            ))?;
        let excess =
            retention
                .num_permits()
                .checked_sub(reserved)
                .ok_or(EngineeringError::Capacity(
                    "retained native declaration envelope",
                ))?;
        let released = retention.split(excess).ok_or(EngineeringError::Integrity(
            "native declaration reservation split",
        ))?;
        drop(released);
        drop(scratch);
        self.check(cancelled, deadline)?;
        Ok(DeclarationSource::Published {
            snapshot_digest,
            contract: Arc::new(Compiled::new(contract, reserved, Box::new(retention))),
        })
    }

    /// The admitted engineering worker retains this streaming CPU/IO task through actual completion.
    /// Each chunk checks the original deadline/retirement outside cache or database locks.
    pub(super) async fn verify_original(
        &self,
        job: &mut Job,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<()> {
        self.check(cancelled, deadline)?;
        let owner = self.owner.upgrade().ok_or(EngineeringError::Stopping)?;
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let checked = info.clone();
        let cancel = cancelled.clone();
        job.blocking(&self.runtime, &self.original, (), move |_| {
            assets.verify(&checked, &mut || owner.check(&cancel, deadline))
        })
        .await?
        .0?;
        self.check(cancelled, deadline)?;
        Ok(())
    }

    /// Verify bounded immutable referenced bytes before/after network capture, outside SQL locks.
    pub(super) async fn verify_capture_documents(
        &self,
        job: &mut Job,
        declarations: &CapturedDeclarations,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<()> {
        let CapturedDeclarations::Published { snapshot } = declarations else {
            return Ok(());
        };
        let mut digests = BTreeSet::from([snapshot.publication.source_digest]);
        digests.extend(
            snapshot
                .contract
                .documents
                .iter()
                .map(|document| document.digest),
        );
        for digest in digests {
            self.check(cancelled, deadline)?;
            let info = self.info(digest).await?;
            self.verify_original(job, &info, cancelled, deadline)
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Originals for EngineeringService {
    async fn read(&self, digest: AssetDigest, context: ReadContext) -> DriverResult<Original> {
        TokioContext::new(async {
            if context.cancel.is_cancelled() || context.max_bytes == 0 { return Err(DriverError::ServiceUnavailable); }
            let reply = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                reply = self.submit(Work::Original { digest, max_bytes: context.max_bytes }, Some(context.deadline.into())) => reply.map_err(source_read_error)?,
            };
            let Reply::Original(original) = reply else { return Err(DriverError::ExecutionError("source original reply kind mismatch".into())); };
            let provenance = source_provenance(original.source).map_err(source_read_error)?;
            Ok(Original::new(digest, provenance, original.bytes))
        }, self.runtime.clone()).await
    }
    async fn compile(
        &self,
        job: Box<dyn Compilation>,
        deadline: TimeInstant,
        cancel: CancellationToken,
    ) -> DriverResult<Arc<CompilationOutput>> {
        TokioContext::new(async {
            if cancel.is_cancelled() {
                return Err(DriverError::ServiceUnavailable);
            }
            if TimeInstant::now() >= deadline {
                return Err(DriverError::Timeout(Duration::ZERO));
            }
            let reply = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                reply = self.submit(Work::Compilation(job), Some(deadline.into())) => reply.map_err(source_read_error)?,
            };
            match reply {
                Reply::Compilation(result) => result,
                _ => Err(DriverError::ExecutionError("native source compilation reply kind mismatch".into())),
            }
        }, self.runtime.clone()).await
    }

    async fn model_input(
        &self,
        digest: AssetDigest,
        context: ReadContext,
    ) -> DriverResult<ModelInput> {
        TokioContext::new(async {
            if context.cancel.is_cancelled() {
                return Err(DriverError::ServiceUnavailable);
            }
            let work = Work::ModelInput {
                digest, max_bytes: context.max_bytes, max_model_bytes: context.max_model_bytes,
            };
            let reply = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                reply = self.submit(work, Some(context.deadline.into())) => reply.map_err(source_read_error)?,
            };
            match reply {
                Reply::ModelInput(source) => Ok(source),
                _ => Err(DriverError::ExecutionError("model source reply kind mismatch".into())),
            }
        }, self.runtime.clone()).await
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/engineering/compiled_model_inspection.rs"]
mod compiled_model_inspection;

/// Keep source admission/time/integrity failures distinct at the native boundary.
fn source_read_error(error: NGError) -> DriverError {
    match error {
        NGError::Engineering(EngineeringError::Capacity(resource)) => {
            DriverError::ResourceExhausted {
                resource: resource.into(),
            }
        }
        NGError::Engineering(EngineeringError::Deadline) => DriverError::Timeout(Duration::ZERO),
        NGError::Engineering(
            EngineeringError::Stopping | EngineeringError::ValidatorUnavailable(_),
        ) => DriverError::ServiceUnavailable,
        NGError::Engineering(EngineeringError::NotFound(_) | EngineeringError::Integrity(_)) => {
            DriverError::ValidationError(error.to_string())
        }
        other => DriverError::ExecutionError(other.to_string()),
    }
}

/// Convert immutable catalog provenance without promoting a document or inferring an edition.
fn source_provenance(source: AssetSource) -> NGResult<Provenance> {
    source.validate()?;
    Ok(match source {
        AssetSource::Document {} => Provenance::Document,
        AssetSource::Scl { profile, .. } => Provenance::Scl { profile },
        AssetSource::Nsd {
            schema, identity, ..
        } => Provenance::Nsd { schema, identity },
        AssetSource::DraftMms {
            draft_id,
            draft_revision,
            endpoint,
            driver_sha256,
            capture_id,
            configuration_epoch,
            association_epoch,
            started_at,
            completed_at,
        } => Provenance::DraftMms {
            draft_id,
            draft_revision,
            endpoint: endpoint.to_string(),
            driver_sha256: driver_sha256.into(),
            capture_id,
            configuration_epoch: configuration_epoch
                .parse()
                .map_err(|_| EngineeringError::Integrity("invalid draft configuration epoch"))?,
            association_epoch: association_epoch
                .parse()
                .map_err(|_| EngineeringError::Integrity("invalid draft association epoch"))?,
            started_at,
            completed_at,
        },
        AssetSource::Mms {
            channel_id,
            configuration_revision,
            capture_id,
            configuration_epoch,
            association_epoch,
            started_at,
            completed_at,
            declarations,
        } => Provenance::Mms {
            channel_id,
            configuration_revision: configuration_revision.into(),
            capture_id,
            configuration_epoch: configuration_epoch
                .parse::<u64>()
                .map_err(|_| EngineeringError::Integrity("invalid source configuration epoch"))?,
            association_epoch: association_epoch
                .parse::<u64>()
                .map_err(|_| EngineeringError::Integrity("invalid source association epoch"))?,
            started_at,
            completed_at,
            declarations,
        },
    })
}
