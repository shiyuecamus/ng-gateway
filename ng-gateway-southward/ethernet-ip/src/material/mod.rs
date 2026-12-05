//! Host-reserved connection catalog capacity, independent of sample staging.

use crate::{
    operation,
    pool::{EipSessionPool, SessionSlot},
    types::{EthernetIpChannel, EthernetIpChannelConfig},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        preparation::{Context, Prepared, Resources},
        RuntimeChannel,
    },
};
use rust_ethernet_ip::{client::schema::SchemaLimits, EipClient};
use std::{
    mem::size_of,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

/// Immutable capacity policy; it contains no remote identity or layout evidence.
pub(crate) struct CatalogCapacity {
    config: EthernetIpChannelConfig,
    bytes: usize,
    active_pool: AtomicBool,
}

fn invalid(message: &str) -> DriverError {
    DriverError::ConfigurationError(message.into())
}

impl CatalogCapacity {
    /// Reserve cache, resize peaks and fixed pool/client owners before IO.
    /// Native scope/template builders share the remaining catalog allowance;
    /// the native storage bound also admits an old buffer during replacement.
    /// Frame, value and control working buffers retain their separate admissions.
    pub(crate) fn new(channel: &EthernetIpChannel) -> DriverResult<Self> {
        channel.validate()?;
        let bytes = channel.config.catalog_capacity_bytes()?;
        Ok(Self {
            config: channel.config.clone(),
            bytes,
            active_pool: AtomicBool::new(false),
        })
    }

    /// Validate the host object without acquiring a pool or changing its owner.
    pub(crate) fn check(
        prepared: &Prepared,
        channel: &EthernetIpChannel,
    ) -> DriverResult<Arc<Self>> {
        let policy = Arc::clone(prepared.resources())
            .downcast_arc::<Self>()
            .map_err(|_| invalid("CIP requires its host-compiled catalog capacity"))?;
        if policy.config != channel.config {
            return Err(invalid(
                "CIP catalog capacity belongs to another channel policy",
            ));
        }
        Ok(policy)
    }

    /// One reservation cannot be multiplied by cloning a connector or Prepared.
    pub(crate) fn claim(
        prepared: &Prepared,
        channel: &EthernetIpChannel,
    ) -> DriverResult<Arc<PoolPermit>> {
        let policy = Self::check(prepared, channel)?;
        policy
            .active_pool
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| DriverError::ResourceExhausted {
                resource: "CIP reserved catalog already owns a live pool".into(),
            })?;
        Ok(Arc::new(PoolPermit {
            policy,
            _prepared: prepared.clone(),
        }))
    }
}

impl EthernetIpChannelConfig {
    /// Borrow policy for admission; do not clone its strings before host reservation.
    pub(crate) fn catalog_capacity_bytes(&self) -> DriverResult<usize> {
        self.validate()?;
        let metadata_bytes = SchemaLimits::from(self)
            .storage_bytes()
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let operation_bytes = operation::capacity_bytes()?;
        let per_client = size_of::<EipClient>()
            .checked_add(size_of::<SessionSlot>())
            .and_then(|bytes| {
                bytes.checked_add(size_of::<Arc<SessionSlot>>() + 2 * size_of::<usize>())
            })
            .and_then(|bytes| bytes.checked_add(metadata_bytes))
            .and_then(|bytes| bytes.checked_add(operation_bytes))
            .ok_or_else(|| invalid("CIP catalog reservation overflow"))?;
        usize::from(self.pool_size)
            .checked_mul(per_client)
            .and_then(|bytes| {
                bytes.checked_add(
                    size_of::<CatalogCapacity>()
                        + size_of::<EipSessionPool>()
                        + size_of::<PoolPermit>()
                        + 6 * size_of::<usize>(),
                )
            })
            .and_then(|bytes| bytes.checked_add(self.host.len()))
            .ok_or_else(|| invalid("CIP pool catalog reservation overflow"))
    }
}

#[async_trait::async_trait]
impl Resources for CatalogCapacity {
    fn retained_bytes(&self) -> usize {
        self.bytes
    }
    fn accepts(&self, channel: &dyn RuntimeChannel) -> bool {
        channel
            .downcast_ref::<EthernetIpChannel>()
            .is_some_and(|channel| channel.config == self.config)
    }
    async fn verify(&self, context: Context) -> DriverResult<()> {
        context.check()?;
        if !self.accepts(context.channel.as_ref()) {
            return Err(invalid("CIP catalog capacity policy changed"));
        }
        Ok(())
    }
}

/// Every pool slot retains this host reservation through its last native owner.
pub(crate) struct PoolPermit {
    policy: Arc<CatalogCapacity>,
    _prepared: Prepared,
}
impl PoolPermit {
    pub(crate) fn check_count(&self, count: usize) -> DriverResult<()> {
        if count != usize::from(self.policy.config.pool_size) {
            return Err(invalid("CIP pool exceeds its admitted catalog count"));
        }
        Ok(())
    }
}
impl Drop for PoolPermit {
    fn drop(&mut self) {
        self.policy.active_pool.store(false, Ordering::Release);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/material.rs"]
mod tests;
