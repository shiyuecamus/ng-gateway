//! Configuration-bound source results and their original host reservations.

use super::{
    catalog::Wire,
    configuration::GooseConfig,
    preparation::{PreparedSource, Request},
};
use crate::{config::config_error, model::GooseChannel};
use ng_gateway_sdk::{
    engineering::{CompilationOutput, ReadContext},
    error::{DriverError, DriverResult},
    southward::{
        preparation::{Context, Resources},
        RuntimeChannel,
    },
};
use std::{mem::size_of, sync::Arc};

/// Each result retains its complete source/NSD graph admission through native retirement.
pub(super) struct Prepared {
    policy: GooseConfig,
    sources: Vec<Arc<CompilationOutput>>,
    bytes: usize,
}

impl Prepared {
    /// Admit policy storage and verification staging without opening an interface.
    pub(super) fn envelope(policy: &GooseConfig) -> DriverResult<usize> {
        policy.validate(ng_gateway_sdk::southward::types::CollectionType::Report)?;
        let mut bytes = size_of::<Self>() + 4 * size_of::<usize>();
        let mut charge = |amount: usize| -> DriverResult<()> {
            bytes = bytes
                .checked_add(amount)
                .filter(|bytes| *bytes <= policy.limits.max_group_model_bytes)
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "GOOSE immutable policy storage".into(),
                })?;
            Ok(())
        };
        charge(policy.capture.interface.capacity())?;
        charge(
            policy
                .sources
                .capacity()
                .checked_mul(size_of::<super::configuration::Source>())
                .ok_or_else(|| config_error("GOOSE source policy capacity overflow"))?,
        )?;
        charge(policy.sources.len() * size_of::<Arc<CompilationOutput>>())?;
        for source in &policy.sources {
            for capacity in [
                source.id.capacity(),
                source.reference.domain.capacity(),
                source.reference.control.capacity(),
                source.reference.access_point.capacity(),
                source.reference.subnetwork.capacity(),
            ] {
                charge(capacity)?;
            }
            charge(
                source
                    .namespaces
                    .data
                    .capacity()
                    .checked_mul(size_of::<ng_gateway_sdk::engineering::AssetDigest>())
                    .ok_or_else(|| config_error("GOOSE data namespace capacity overflow"))?,
            )?;
            charge(
                source
                    .namespaces
                    .services
                    .capacity()
                    .checked_mul(size_of::<
                        ng_gateway_sdk::engineering::namespaces::NamespaceService,
                    >())
                    .ok_or_else(|| config_error("GOOSE service namespace capacity overflow"))?,
            )?;
            for binding in &source.namespaces.services {
                charge(
                    binding
                        .primitives
                        .capacity()
                        .checked_mul(size_of::<
                            ng_gateway_sdk::engineering::namespaces::MappingPrimitive,
                        >())
                        .ok_or_else(|| config_error("GOOSE mapping primitive capacity overflow"))?,
                )?;
            }
        }
        // References and policy clones coexist while the real source jobs/read owners complete.
        bytes
            .checked_mul(2)
            .filter(|bytes| *bytes <= policy.limits.max_group_model_bytes)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "GOOSE preparation staging".into(),
            })
    }

    pub(super) async fn load(context: Context) -> DriverResult<Arc<dyn Resources>> {
        context.check()?;
        let channel = context
            .channel
            .downcast_ref::<GooseChannel>()
            .ok_or_else(|| config_error("foreign GOOSE preparation channel"))?;
        channel.config.validate(channel.collection_type)?;
        let bytes = Self::envelope(&channel.config)?;
        let mut sources = Vec::new();
        sources
            .try_reserve_exact(channel.config.sources.len())
            .map_err(|_| DriverError::ResourceExhausted {
                resource: "GOOSE source preparation references".into(),
            })?;
        for source in &channel.config.sources {
            context.check()?;
            let output = PreparedSource::compile(
                Request {
                    source: source.reference.clone(),
                    namespaces: source.namespaces.clone(),
                },
                context.originals.as_ref(),
                channel.config.limits.compilation,
                context.deadline,
                context.cancel.clone(),
            )
            .await?;
            PreparedSource::wire(Arc::clone(&output), source.selection())?;
            sources.push(output);
        }
        context.check()?;
        Ok(Arc::new(Self {
            policy: channel.config.clone(),
            sources,
            bytes,
        }))
    }

    pub(super) fn wire(&self, index: usize) -> DriverResult<Wire> {
        let source = self
            .policy
            .sources
            .get(index)
            .ok_or_else(|| config_error("GOOSE prepared source index is absent"))?;
        let owner = self
            .sources
            .get(index)
            .ok_or_else(|| config_error("GOOSE compiled source owner is absent"))?;
        PreparedSource::wire(Arc::clone(owner), source.selection())
    }
}

#[async_trait::async_trait]
impl Resources for Prepared {
    fn retained_bytes(&self) -> usize {
        self.bytes
    }
    fn accepts(&self, channel: &dyn RuntimeChannel) -> bool {
        channel
            .downcast_ref::<GooseChannel>()
            .is_some_and(|channel| {
                channel.config == self.policy
                    && channel.period.is_none()
                    && channel.collection_type
                        == ng_gateway_sdk::southward::types::CollectionType::Report
            })
    }
    async fn verify(&self, context: Context) -> DriverResult<()> {
        context.check()?;
        if !self.accepts(context.channel.as_ref()) {
            return Err(config_error(
                "GOOSE compiled sources do not match the complete channel policy",
            ));
        }
        let read = ReadContext {
            deadline: context.deadline,
            cancel: context.cancel.clone(),
            max_bytes: self.policy.limits.compilation.max_original_bytes,
            max_model_bytes: self.policy.limits.compilation.max_graph_bytes,
        };
        for source in &self.sources {
            context.check()?;
            source
                .value::<PreparedSource>()
                .ok_or_else(|| config_error("foreign GOOSE source result"))?
                .verify_originals(context.originals.as_ref(), read.clone())
                .await?;
        }
        context.check()
    }
}
