//! Host-reserved connection catalog capacity, independent of sample staging.

use crate::types::{EthernetIpChannel, EthernetIpChannelConfig};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        preparation::{Context, Prepared, Resources},
        RuntimeChannel,
    },
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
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
    /// Bind the catalog reservation to the validated channel before any I/O.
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
    /// Allow each connection to retain its old catalog while building its replacement.
    pub(crate) fn catalog_capacity_bytes(&self) -> DriverResult<usize> {
        self.validate()?;
        self.max_metadata_bytes
            .checked_mul(2)
            .and_then(|bytes| bytes.checked_mul(usize::from(self.pool_size)))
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
