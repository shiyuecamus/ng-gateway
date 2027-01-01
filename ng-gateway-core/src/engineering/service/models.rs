//! Verified model compilation, namespace loading and bounded graph caching.

use super::{Cache, CacheEntry, EngineeringService, Job, SourceOwner};
use crate::engineering::{
    input::{diagnostic, Source},
    quota_meter::{EngineeringPermit, Lane},
};
use bytes::Bytes;
use ng_engineering_iec61850::nsd_input::NamespaceFacts;
use ng_gateway_domain::{
    domain::engineering::{AssetInfo, AssetSource},
    error::{engineering::EngineeringError, NGResult},
    settings::EngineeringAssetQuotaLimits,
};
use ng_gateway_sdk::engineering::{Compiled, Graph, NsdIdentity, NsdRole};
use ng_gateway_xsd::dialect::Dialect;
use ng_proto_iec61850::{
    engineering::Model,
    nsd::{Document, Error as NsdError, Limits as NgProtoIec61850NsdLimits},
    scl::Limits,
};
use std::{mem, sync::Arc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

impl Cache {
    fn evict_oldest(&mut self) -> bool {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.tick)
            .map(|(digest, _)| *digest);
        if let Some(oldest) = oldest {
            self.entries.remove(&oldest);
            self.evictions = self.evictions.saturating_add(1);
            true
        } else {
            false
        }
    }
}

impl EngineeringService {
    /// Reserve the exact model or native construction envelope after evicting cache references.
    /// References held by active readers and CPU jobs keep their original admission charged.
    pub(super) fn reserve_model(
        &self,
        bytes: usize,
    ) -> Result<EngineeringPermit, EngineeringError> {
        let permits = u32::try_from(bytes)
            .ok()
            .filter(|_| bytes > 0 && bytes <= self.settings.max_model_bytes)
            .ok_or_else(|| {
                self.quota.refuse_model_envelope();
                EngineeringError::Capacity("engineering model reservation envelope")
            })?;
        loop {
            if let Some(permit) = self.quota.reserve(&self.models, Lane::Model, permits) {
                return Ok(permit);
            }
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?;
            if !cache.evict_oldest() {
                self.quota.refuse_model_pool();
                return Err(EngineeringError::Capacity(
                    "retained engineering model bytes",
                ));
            }
        }
    }

    /// Compile only in a count/memory-admitted blocking lane and retain its join.
    pub(super) async fn compile(
        &self,
        job: &mut Job,
        source: Source,
        permit: EngineeringPermit,
    ) -> NGResult<(SourceOwner, Arc<Compiled<Model>>)> {
        let mut limits = self.limits();
        if let Some((_, admitted)) = source.scl_input() {
            limits.max_input_bytes = admitted.len();
        }
        job.blocking(&self.runtime, &self.original, Some(permit), move |permit| {
            let model = source.compile(limits)?;
            let permit = permit
                .take()
                .ok_or(EngineeringError::Integrity("model reservation is absent"))?;
            let model = Arc::new(Compiled::new(model, permit.num_permits(), Box::new(permit)));
            let source = SourceOwner {
                source,
                _model: Some(Arc::clone(&model) as Arc<dyn Graph>),
                _source_admission: None,
            };
            Ok((source, model))
        })
        .await?
        .0
    }

    /// Cache complete validated graphs; count eviction does not release active readers.
    pub(super) fn cache_graph<T: Send + Sync + 'static>(
        &self,
        info: &AssetInfo,
        model: Arc<Compiled<T>>,
    ) -> Result<(), EngineeringError> {
        info.source.validate()?;
        if model.reserved_bytes == 0 || model.reserved_bytes > self.settings.max_model_bytes {
            return Err(EngineeringError::Integrity(
                "cached model does not retain its complete allocation admission",
            ));
        }
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?;
        cache.tick = cache.tick.saturating_add(1);
        let tick = cache.tick;
        cache.entries.insert(
            info.digest,
            CacheEntry {
                source: info.source.clone(),
                graph: model,
                tick,
            },
        );
        let excess = cache
            .entries
            .len()
            .saturating_sub(self.settings.max_cached_models);
        for _ in 0..excess {
            cache.evict_oldest();
        }
        cache.peak_entries = cache.peak_entries.max(cache.entries.len());
        Ok(())
    }

    /// Reload only digest-verified bytes; online connections never participate in this path.
    pub(super) async fn load_model(
        &self,
        job: &mut Job,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Arc<Compiled<Model>>> {
        self.check(cancelled, deadline)?;
        info.source.validate()?;
        if matches!(
            info.source,
            AssetSource::Document {} | AssetSource::Nsd { .. }
        ) {
            return Err(EngineeringError::InvalidInput(
                "source is not a server engineering model".into(),
            )
            .into());
        }
        let cached = {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?;
            cache.tick = cache.tick.saturating_add(1);
            let tick = cache.tick;
            cache
                .entries
                .get_mut(&info.digest)
                .map(|entry| {
                    if entry.source != info.source {
                        return Err(EngineeringError::Integrity(
                            "cached source provenance differs from catalog",
                        ));
                    }
                    entry.tick = tick;
                    Ok(Arc::clone(&entry.graph))
                })
                .transpose()?
        };
        if let Some(graph) = cached {
            self.verify_original(job, info, cancelled, deadline).await?;
            if matches!(info.source, AssetSource::Scl { .. }) {
                self.validator()?
                    .check_authority(&cancelled.into(), deadline)
                    .await?;
            }
            return graph.downcast_arc::<Compiled<Model>>().map_err(|_| {
                EngineeringError::Integrity("cached source is not a server model").into()
            });
        }
        let permit = self.reserve_model(self.settings.max_model_bytes)?;
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let info_copy = info.clone();
        let limits = Limits {
            max_input_bytes: EngineeringAssetQuotaLimits::MAX_INPUT_BYTES,
            ..self.limits()
        };
        let (source, permit) = job
            .blocking(&self.runtime, &self.original, permit, move |_| {
                Source::reload(
                    Bytes::from(assets.read(&info_copy)?),
                    &info_copy.source,
                    limits,
                )
            })
            .await?;
        let source = source?;
        self.check(cancelled, deadline)?;
        if let Some((profile, _)) = source.scl_input() {
            self.validator()?
                .validate(
                    Dialect::Scl(profile),
                    source.original.clone(),
                    limits.max_input_bytes,
                    cancelled,
                    deadline,
                )
                .await?;
        }
        let (_, model) = self.compile(job, source, permit).await?;
        self.check(cancelled, deadline)?;
        if matches!(info.source, AssetSource::Scl { .. }) {
            self.validator()?
                .check_authority(&cancelled.into(), deadline)
                .await?;
        }
        self.cache_graph(info, Arc::clone(&model))?;
        Ok(model)
    }

    /// One retained host path validates NSD schema and complete semantics under shared admission.
    pub(super) async fn namespace_source(
        &self,
        job: &mut Job,
        input: (Bytes, EngineeringPermit),
        role: NsdRole,
        input_limit: usize,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<(SourceOwner, Arc<Compiled<Document>>)> {
        self.check(cancelled, deadline)?;
        let (original, reservation) = input;
        let limits = NgProtoIec61850NsdLimits {
            max_input_bytes: input_limit,
            max_bytes: self.settings.max_model_bytes,
            max_work: self.settings.max_source_work,
            ..NgProtoIec61850NsdLimits::default()
        };
        let parse_cancelled = cancelled.clone();
        let (result, mut reservation) = job
            .blocking(&self.runtime, &self.original, reservation, move |_| {
                Source::parse_nsd(original, role, limits, &mut || {
                    if parse_cancelled.is_cancelled() || Instant::now() >= deadline {
                        Err(NsdError::Cancelled)
                    } else {
                        Ok(())
                    }
                })
            })
            .await?;
        let (source, namespace) = result.map_err(|error| {
            if matches!(
                error,
                NsdError::Capacity {
                    resource: "semantic work",
                    ..
                }
            ) {
                self.quota.refuse_nsd_source_work();
            }
            EngineeringError::InvalidInput(diagnostic(&error.to_string(), 4096))
        })?;
        self.check(cancelled, deadline)?;
        self.validator()?
            .validate(
                Dialect::Nsd(namespace.format()),
                source.original.clone(),
                input_limit,
                cancelled,
                deadline,
            )
            .await?;
        self.check(cancelled, deadline)?;
        let reserved_bytes = namespace
            .retained_bytes()
            .checked_add(
                mem::size_of::<Compiled<Document>>()
                    + 2 * mem::size_of::<usize>()
                    + mem::size_of::<EngineeringPermit>(),
            )
            .ok_or(EngineeringError::Capacity("complete NSD graph owner"))?;
        if reserved_bytes > reservation.num_permits() {
            return Err(EngineeringError::Capacity("complete retained NSD graph").into());
        }
        let excess = reservation.num_permits() - reserved_bytes;
        let source_admission = reservation
            .split(excess)
            .ok_or(EngineeringError::Integrity(
                "NSD graph admission cannot be trimmed",
            ))?;
        let model = Arc::new(Compiled::new(
            namespace,
            reserved_bytes,
            Box::new(reservation),
        ));
        Ok((
            SourceOwner {
                source,
                _model: Some(Arc::clone(&model) as Arc<dyn Graph>),
                _source_admission: Some(source_admission),
            },
            model,
        ))
    }

    /// Restart/native reads reverify originals and source metadata before exposing a typed graph.
    pub(super) async fn load_namespace(
        &self,
        job: &mut Job,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Arc<Compiled<Document>>> {
        self.check(cancelled, deadline)?;
        if !matches!(info.source, AssetSource::Nsd { .. }) {
            return Err(EngineeringError::Integrity("namespace source role is absent").into());
        }
        info.source.validate()?;
        let role = match &info.source {
            AssetSource::Nsd { identity, .. } => identity.role(),
            _ => return Err(EngineeringError::Integrity("namespace source role is absent").into()),
        };
        let cached = {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?;
            cache.tick = cache.tick.saturating_add(1);
            let tick = cache.tick;
            cache
                .entries
                .get_mut(&info.digest)
                .map(|entry| {
                    if entry.source != info.source {
                        return Err(EngineeringError::Integrity(
                            "cached source provenance differs from catalog",
                        ));
                    }
                    entry.tick = tick;
                    Ok(Arc::clone(&entry.graph))
                })
                .transpose()?
        };
        let was_cached = cached.is_some();
        let model = if let Some(graph) = cached {
            self.verify_original(job, info, cancelled, deadline).await?;
            graph
                .downcast_arc::<Compiled<Document>>()
                .map_err(|_| EngineeringError::Integrity("cached source is not an NSD namespace"))?
        } else {
            let reservation = self.reserve_model(self.settings.max_model_bytes)?;
            let store = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
            let checked = info.clone();
            let (bytes, reservation) = job
                .blocking(&self.runtime, &self.original, reservation, move |_| {
                    store.read(&checked)
                })
                .await?;
            let bytes = bytes?;
            let input_limit = bytes.len();
            self.check(cancelled, deadline)?;
            self.namespace_source(
                job,
                (Bytes::from(bytes), reservation),
                role,
                input_limit,
                cancelled,
                deadline,
            )
            .await?
            .1
        };
        let matches = match &info.source {
            AssetSource::Nsd {
                schema, identity, ..
            } => {
                model.model().format().identifier() == schema
                    && NsdIdentity::from(NamespaceFacts(model.model().identity())) == *identity
            }
            _ => false,
        };
        if !matches {
            return Err(EngineeringError::Integrity(
                "NSD original and durable namespace coordinates differ",
            )
            .into());
        }
        self.validator()?
            .check_authority(&cancelled.into(), deadline)
            .await?;
        if !was_cached {
            self.cache_graph(info, Arc::clone(&model))?;
        }
        self.check(cancelled, deadline)?;
        Ok(model)
    }
}
