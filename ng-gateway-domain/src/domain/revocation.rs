//! Startup-only budgets for irreversible host revocation knowledge.

use serde::{Deserialize, Serialize};

/// Count and bytes remain held through the real host transaction completion.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RevocationLimits {
    /// Historical issuer/scope floors are never evicted to admit another scope.
    pub max_scopes: usize,
    /// Maximum concurrent or queued host admissions.
    pub max_pending: usize,
    /// Maximum retained request bytes across owned admissions.
    pub max_pending_bytes: usize,
    /// Maximum complete-CRL generations in a single atomic request.
    pub max_generations: usize,
}

impl Default for RevocationLimits {
    fn default() -> Self {
        Self {
            max_scopes: 8192,
            max_pending: 16,
            max_pending_bytes: 1024 * 1024,
            max_generations: 256,
        }
    }
}

impl RevocationLimits {
    /// Bound all allocation and semaphore representations at startup.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=65536).contains(&self.max_scopes)
            || !(1..=1024).contains(&self.max_pending)
            || !(1..=256).contains(&self.max_generations)
            || self.max_pending_bytes
                < self.max_generations
                    * std::mem::size_of::<ng_gateway_sdk::revocation::CrlGeneration>()
                    + 256
            || self.max_pending_bytes > 64 * 1024 * 1024
        {
            return Err("invalid host revocation admission budgets");
        }
        Ok(())
    }
}
