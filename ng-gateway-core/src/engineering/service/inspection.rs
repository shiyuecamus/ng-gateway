//! Bounded model reads, mapping previews and GOOSE source planning.

use super::{EngineeringService, Job, PageReservation};
use crate::engineering::{
    browse::Browser,
    comparison::{Comparer, Sources as ComparisonSources},
    goose::{Input as GooseInput, NamespaceOriginal, Planner as GoosePlanner},
    mapping::Mapper,
    observed,
};
use ng_gateway_domain::{
    domain::{
        engineering::{
            AssetInfo, AssetPreview, AssetSource, BrowsePage, BrowseRequest, ComparisonPage,
            ComparisonRequest, MappingPreview, MappingRequest,
        },
        engineering_goose::{SourcePlan, SourceRequest},
        ied_contract::CapturedDeclarations,
    },
    error::{engineering::EngineeringError, NGResult},
    ports::engineering::EngineeringOutput,
};
use ng_gateway_sdk::engineering::{AssetDigest, Compiled, NsdRole};
use ng_proto_iec61850::{
    engineering::comparison::Error as ComparisonError, error::ProtocolError, nsd::Document,
};
use std::sync::Arc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

impl EngineeringService {
    pub(super) async fn preview_page(
        &self,
        mut job: Job,
        digest: AssetDigest,
        offset: usize,
        limit: usize,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<EngineeringOutput<AssetPreview>> {
        if limit == 0 || limit > self.settings.max_preview_page {
            self.observe_page_item_refusal(limit);
            return Err(EngineeringError::InvalidInput(
                "preview page exceeds its item budget".into(),
            )
            .into());
        }
        let output = self.reserve_page()?;
        let info = self.info(digest).await?;
        let model = self
            .load_model(&mut job, &info, cancelled, deadline)
            .await?;
        self.check(cancelled, deadline)?;
        let page = Browser::new(
            model.model(),
            digest,
            self.settings.max_preview_page,
            self.settings.max_browse_bytes,
        )
        .preview(info, offset, limit)?;
        drop(job);
        Ok(EngineeringOutput::new(page, Box::new(output)))
    }

    pub(super) async fn mapping_page(
        &self,
        mut job: Job,
        digest: AssetDigest,
        request: MappingRequest,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<EngineeringOutput<MappingPreview>> {
        self.validate_mapping(&request)?;
        let output = self.reserve_mapping_output()?;
        let info = self.info(digest).await?;
        let model = self
            .load_model(&mut job, &info, cancelled, deadline)
            .await?;
        self.check(cancelled, deadline)?;
        let maximum_points = self.settings.max_mapping_points;
        let maximum_bytes = self.settings.max_mapping_bytes;
        let page = job
            .blocking(&self.runtime, &self.original, Some(output), move |output| {
                let page = Mapper::new(model.model(), maximum_points, maximum_bytes)
                    .compile(digest, &request)?;
                let output = output.take().ok_or(EngineeringError::Integrity(
                    "mapping output reservation is absent",
                ))?;
                Ok::<_, EngineeringError>(EngineeringOutput::new(page, Box::new(output)))
            })
            .await?
            .0?;
        self.check(cancelled, deadline)?;
        drop(job);
        Ok(page)
    }

    pub(super) async fn goose_source_plan(
        &self,
        mut job: Job,
        request: SourceRequest,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Box<EngineeringOutput<SourcePlan>>> {
        let validator = self.validator()?;
        let signal = cancelled.into();
        validator.check_authority(&signal, deadline).await?;
        GoosePlanner::validate(&request)?;
        let bytes = u32::try_from(self.settings.max_source_bytes)
            .map_err(|_| EngineeringError::Capacity("GOOSE source byte budget overflow"))?;
        let output = PageReservation::new(
            &self.source_outputs,
            bytes as usize,
            "retained GOOSE source-plan bytes",
        )?;
        let scratch = Arc::clone(&self.source_scratch)
            .try_acquire_many_owned(bytes)
            .map_err(|_| EngineeringError::Capacity("GOOSE source construction bytes"))?;
        let declaration_info = self.info(request.declaration.digest).await?;
        let observation_info = self.info(request.observation.digest).await?;
        GoosePlanner::validate_sources(&declaration_info, &observation_info)?;
        let declaration = self
            .load_model(&mut job, &declaration_info, cancelled, deadline)
            .await?;
        let observation = self
            .load_model(&mut job, &observation_info, cancelled, deadline)
            .await?;
        let capture_assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let capture_info = observation_info.clone();
        if capture_info
            .size_bytes
            .checked_mul(4)
            .is_none_or(|required| required > u64::from(bytes))
        {
            return Err(EngineeringError::Capacity("GOOSE captured declaration scratch").into());
        }
        let (captured_declarations, scratch) = job
            .blocking(&self.runtime, &self.original, scratch, move |_| {
                let original = capture_assets.read(&capture_info)?;
                observed::captured_declarations(
                    &original,
                    &capture_info.source,
                    (bytes as usize)
                        .checked_sub(original.len())
                        .ok_or(EngineeringError::Capacity("GOOSE captured original bytes"))?,
                )
            })
            .await?;
        let captured_declarations = captured_declarations?;
        self.verify_capture_documents(&mut job, &captured_declarations, cancelled, deadline)
            .await?;
        if let CapturedDeclarations::Published { snapshot } = &captured_declarations {
            for claim in &snapshot.contract.substitution {
                let original = self.info(claim.source).await?;
                if !matches!(original.source, AssetSource::Document {}) {
                    return Err(EngineeringError::Integrity(
                        "PICS assertion source is not a supporting original",
                    )
                    .into());
                }
                self.verify_original(&mut job, &original, cancelled, deadline)
                    .await?;
            }
        }
        let mut namespace_owners = Vec::new();
        let originals = request
            .namespaces
            .data
            .iter()
            .copied()
            .map(|digest| (digest, NsdRole::Data))
            .chain(request.namespaces.services.iter().flat_map(|binding| {
                [
                    (binding.service, NsdRole::Service),
                    (binding.applicability, NsdRole::Applicability),
                ]
            }));
        for (digest, role) in originals {
            if namespace_owners
                .iter()
                .any(|(info, _): &(AssetInfo, Arc<Compiled<Document>>)| info.digest == digest)
            {
                continue;
            }
            self.check(cancelled, deadline)?;
            let info = self.info(digest).await?;
            if !matches!(&info.source, AssetSource::Nsd { identity, .. } if identity.role() == role)
            {
                return Err(EngineeringError::Integrity(
                    "GOOSE namespace original has a different committed role",
                )
                .into());
            }
            let owner = self
                .load_namespace(&mut job, &info, cancelled, deadline)
                .await?;
            namespace_owners
                .try_reserve(1)
                .map_err(|_| EngineeringError::Capacity("retained namespace source references"))?;
            namespace_owners.push((info, owner));
        }
        self.check(cancelled, deadline)?;
        let settings = self.settings.clone();
        let source_cancelled = cancelled.clone();
        let page = job
            .blocking(
                &self.runtime,
                &self.original,
                (scratch, Some(output)),
                move |retained| {
                    let mut namespaces = Vec::new();
                    namespaces
                        .try_reserve_exact(namespace_owners.len())
                        .map_err(|_| {
                            EngineeringError::Capacity("namespace borrowed source references")
                        })?;
                    for (info, owner) in &namespace_owners {
                        namespaces.push(NamespaceOriginal {
                            model: owner.model(),
                            info,
                        });
                    }
                    let result = GoosePlanner::new(&settings).compile(
                        GooseInput {
                            captured_declarations,
                            namespaces,
                            declaration: declaration.model(),
                            declaration_info,
                            observation: observation.model(),
                            observation_info,
                        },
                        request,
                        &mut || {
                            if source_cancelled.is_cancelled() {
                                Err(ProtocolError::Cancelled)
                            } else if Instant::now() >= deadline {
                                Err(ProtocolError::DeadlineExceeded)
                            } else {
                                Ok(())
                            }
                        },
                    );
                    let page = result?;
                    let output = retained.1.take().ok_or(EngineeringError::Integrity(
                        "GOOSE output reservation is absent",
                    ))?;
                    Ok::<_, EngineeringError>(EngineeringOutput::new(page, Box::new(output)))
                },
            )
            .await?
            .0?;
        validator.check_authority(&signal, deadline).await?;
        self.check(cancelled, deadline)?;
        drop(job);
        Ok(Box::new(page))
    }

    pub(super) async fn comparison_page(
        &self,
        mut job: Job,
        request: ComparisonRequest,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Box<EngineeringOutput<ComparisonPage>>> {
        Comparer::validate(&request, self.settings.max_preview_page)
            .inspect_err(|_| self.observe_page_item_refusal(request.limit))?;
        let output = self.reserve_page()?;
        let declaration_info = self.info(request.declaration.digest).await?;
        let observation_info = self.info(request.observation.digest).await?;
        Comparer::validate_sources(&declaration_info, &observation_info)?;
        let declaration = self
            .load_model(&mut job, &declaration_info, cancelled, deadline)
            .await?;
        let observation = self
            .load_model(&mut job, &observation_info, cancelled, deadline)
            .await?;
        let declarations = self
            .native_declarations(&mut job, &observation_info, None, cancelled, deadline)
            .await?;
        self.check(cancelled, deadline)?;
        let settings = self.settings.clone();
        // The retained host job owns both model reservations, its configured
        // comparison scratch bound and this bounded CPU worker until join.
        let comparison_cancelled = cancelled.clone();
        let quota = Arc::clone(&self.quota);
        let page = job
            .blocking(&self.runtime, &self.original, Some(output), move |output| {
                let page = Comparer::new(&settings, &quota).page(
                    ComparisonSources {
                        declaration: declaration.model(),
                        declaration_info,
                        observation: observation.model(),
                        observation_info,
                        declarations: &declarations,
                    },
                    request,
                    &mut || {
                        if comparison_cancelled.is_cancelled() {
                            Err(ComparisonError::Cancelled)
                        } else if Instant::now() >= deadline {
                            Err(ComparisonError::Deadline)
                        } else {
                            Ok(())
                        }
                    },
                )?;
                let output = output.take().ok_or(EngineeringError::Integrity(
                    "comparison output reservation is absent",
                ))?;
                Ok::<_, EngineeringError>(EngineeringOutput::new(page, Box::new(output)))
            })
            .await?
            .0?;
        self.check(cancelled, deadline)?;
        drop(job);
        Ok(Box::new(page))
    }

    pub(super) async fn browse_page(
        &self,
        mut job: Job,
        digest: AssetDigest,
        request: BrowseRequest,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<EngineeringOutput<BrowsePage>> {
        Browser::validate_request(&request, self.settings.max_preview_page)
            .inspect_err(|_| self.observe_page_item_refusal(request.limit))?;
        let output = self.reserve_page()?;
        let info = self.info(digest).await?;
        let model = self
            .load_model(&mut job, &info, cancelled, deadline)
            .await?;
        self.check(cancelled, deadline)?;
        let page = Browser::new(
            model.model(),
            digest,
            self.settings.max_preview_page,
            self.settings.max_browse_bytes,
        )
        .page(request)?;
        drop(job);
        Ok(EngineeringOutput::new(page, Box::new(output)))
    }
}
