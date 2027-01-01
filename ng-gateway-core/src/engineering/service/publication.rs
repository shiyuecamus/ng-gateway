//! Revision recovery and bounded configuration proposals for validated mappings.

use super::{EngineeringService, Job};
use crate::{
    configuration::{publication::PreparedPublication, ConfigurationCoordinator},
    engineering::{
        goose::Planner as GoosePlanner,
        goose_mapping::{self, SourceInput},
        mapping::Mapper,
        quota_meter::Lane,
    },
};
use ng_gateway_domain::{
    domain::{
        engineering::AssetSource,
        engineering_publication::{PublicationAcquisition, PublicationMapping, PublicationRequest},
    },
    error::{engineering::EngineeringError, NGResult},
    ports::engineering::EngineeringOutput,
};
use ng_gateway_sdk::engineering::AssetDigest;
use std::sync::Arc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

impl EngineeringService {
    pub(super) async fn verify_revision(
        &self,
        mut job: Job,
        channel_id: i32,
        revision: u64,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<()> {
        let mut after = None;
        loop {
            self.check(cancelled, deadline)?;
            let digests = self
                .capture_store
                .activation_originals_page(channel_id, revision, after)
                .await?;
            if digests.is_empty() {
                if after.is_none() {
                    return Err(EngineeringError::Integrity(
                        "published revision has no durable original",
                    )
                    .into());
                }
                break;
            }
            for digest in digests {
                self.check(cancelled, deadline)?;
                let info = self.info(digest).await?;
                self.verify_original(&mut job, &info, cancelled, deadline)
                    .await?;
                after = Some(digest);
            }
        }
        Ok(())
    }

    pub(super) async fn build_proposal(
        &self,
        mut job: Job,
        digest: AssetDigest,
        request: Box<PublicationRequest>,
        coordinator: Arc<ConfigurationCoordinator>,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Box<PreparedPublication>> {
        match &request.acquisition {
            PublicationAcquisition::Mms { mapping, contract } => {
                self.validate_mapping(mapping)?;
                contract.validate()?;
            }
            PublicationAcquisition::Goose { mapping } => {
                goose_mapping::validate(digest, mapping, &self.settings)
                    .inspect_err(|_| self.observe_mapping_item_refusal(mapping.points.len()))?;
            }
        }
        let snapshot_admission = self
            .quota
            .reserve(
                &self.publication_snapshots,
                Lane::PublicationSnapshot,
                self.settings.max_mapping_bytes as u32,
            )
            .ok_or(EngineeringError::Capacity(
                "engineering publication snapshot bytes",
            ))?;
        let output = self.reserve_mapping_output()?;
        let info = self.info(digest).await?;
        for document in request
            .acquisition
            .contract()
            .into_iter()
            .flat_map(|contract| &contract.documents)
        {
            let info = self.info(document.digest).await?;
            self.verify_original(&mut job, &info, cancelled, deadline)
                .await?;
        }
        let model = self
            .load_model(&mut job, &info, cancelled, deadline)
            .await?;
        let mut goose_inputs = Vec::new();
        if let PublicationAcquisition::Goose { mapping } = &request.acquisition {
            if !matches!(info.source, AssetSource::Scl { .. }) {
                return Err(EngineeringError::InvalidInput(
                    "GOOSE publication primary original must be SCL".into(),
                )
                .into());
            }
            goose_inputs
                .try_reserve_exact(mapping.sources.len())
                .map_err(|_| EngineeringError::Capacity("GOOSE publication source references"))?;
            for source in &mapping.sources {
                self.check(cancelled, deadline)?;
                let observation = self.info(source.selection.observation.digest).await?;
                GoosePlanner::validate_sources(&info, &observation)?;
                let graph = self
                    .load_model(&mut job, &observation, cancelled, deadline)
                    .await?;
                let declarations = self
                    .native_declarations(&mut job, &observation, None, cancelled, deadline)
                    .await?;
                goose_inputs.push(SourceInput {
                    observation: graph,
                    declarations,
                });
            }
        }
        let snapshot = coordinator
            .publication_snapshot(&request, &self.settings)
            .await?;
        self.check(cancelled, deadline)?;
        let settings = self.settings.clone();
        let material_coordinator = Arc::clone(&coordinator);
        let compile_cancelled = cancelled.clone();
        let (proposal, (snapshot_admission, _)) = job
            .blocking(
                &self.runtime,
                &self.original,
                (snapshot_admission, Some(output)),
                move |retained| {
                    let mapping = match &request.acquisition {
                        PublicationAcquisition::Mms { mapping, .. } => PublicationMapping::from(
                            Mapper::new(
                                model.model(),
                                settings.max_mapping_points,
                                settings.max_mapping_bytes,
                            )
                            .compile(digest, mapping)?,
                        ),
                        PublicationAcquisition::Goose { mapping } => {
                            PublicationMapping::from(goose_mapping::compile(
                                digest,
                                mapping,
                                model.model(),
                                &goose_inputs,
                                &settings,
                                &mut || {
                                    if compile_cancelled.is_cancelled() {
                                        Err(EngineeringError::Stopping)
                                    } else if Instant::now() >= deadline {
                                        Err(EngineeringError::Deadline)
                                    } else {
                                        Ok(())
                                    }
                                },
                            )?)
                        }
                    };
                    let output = retained.1.take().ok_or(EngineeringError::Integrity(
                        "publication output reservation is absent",
                    ))?;
                    coordinator.prepare_publication(
                        *request,
                        EngineeringOutput::new(mapping, Box::new(output)),
                        snapshot,
                        settings,
                    )
                },
            )
            .await?;
        let mut proposal = proposal?;
        self.check(cancelled, deadline)?;
        material_coordinator
            .check_publication_names(&proposal)
            .await?;
        self.check(cancelled, deadline)?;
        // The complete publication CPU job has joined. Native material preparation
        // may now call this same Originals owner; retaining this slot would reject
        // its own nested work when max_jobs is one. Snapshot/output reservations
        // and the admitted outer completion task remain owned throughout.
        drop(job);
        material_coordinator
            .prepare_publication_materials(
                &mut proposal,
                deadline.into_std(),
                cancelled.child_token(),
            )
            .await?;
        self.check(cancelled, deadline)?;
        drop(snapshot_admission);
        Ok(Box::new(proposal))
    }
}
