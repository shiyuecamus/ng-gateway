//! Immutable protocol-specific compiled collection plans.
//!
//! Each compiled plan captures the protocol-level batching, addressing, frame
//! templates, and decoding bindings for one scheduled group under a concrete
//! [`CollectionPlanCacheKey`]. The host caches and reuses the plan across ticks
//! until configuration activation, transport session, or negotiated session
//! capabilities change.

use crate::admission::{ByteBudget, ByteLease};
use downcast_rs::{impl_downcast, DowncastSync};
use ng_gateway_models::collection::CollectionPlanCacheKey;
use std::{alloc::Layout, fmt::Debug, sync::Arc};

/// Immutable protocol-specific collection plan compiled once per valid cache key.
///
/// Implementations MUST meter all retained protocol plan memory against the
/// host-supplied [`ByteBudget`] and release that lease only when dropped after
/// the final in-flight tick completes.
pub trait CompiledProtocolPlan: DowncastSync + Send + Sync + Debug + 'static {
    /// Complete invalidation key authorizing reuse of this compiled plan.
    fn cache_key(&self) -> CollectionPlanCacheKey;

    /// Total dynamic bytes currently retained by this compiled protocol plan.
    fn retained_bytes(&self) -> usize;
}

impl_downcast!(sync CompiledProtocolPlan);

/// Zero-work compiled plan for push-only drivers (e.g., IEC 104, DNP3) and empty groups.
#[derive(Debug)]
pub struct EmptyProtocolPlan {
    cache_key: CollectionPlanCacheKey,
    lease: ByteLease,
}

impl EmptyProtocolPlan {
    /// Reserve exact control-block metadata and construct an empty compiled plan.
    pub fn try_new(cache_key: CollectionPlanCacheKey, budget: &ByteBudget) -> Option<Arc<Self>> {
        let bytes = Layout::new::<[usize; 2]>()
            .extend(Layout::new::<Self>())
            .ok()?
            .0
            .pad_to_align()
            .size();
        let lease = budget.reserve(bytes)?;
        Some(Arc::new(Self { cache_key, lease }))
    }
}

impl CompiledProtocolPlan for EmptyProtocolPlan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}
