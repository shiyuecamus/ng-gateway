//! Immutable protocol-specific compiled collection plans.
//!
//! Each compiled plan captures the protocol-level batching, addressing, frame
//! templates, and decoding bindings for one scheduled group under a concrete
//! [`CollectionPlanCacheKey`]. The host caches and reuses the plan across ticks
//! until configuration activation, transport session, or negotiated session
//! capabilities change.

use super::{CollectionContext, CollectionOutcome, PointCollectionResult, PointCollectionStatus};
use crate::{
    admission::{ByteBudget, ByteLease},
    error::{DriverError, DriverResult},
    southward::CollectItem,
};
use downcast_rs::{impl_downcast, DowncastSync};
use ng_gateway_models::collection::CollectionPlanCacheKey;
use std::{alloc::Layout, fmt::Debug, sync::Arc};

/// Sum of distinct allocations owned simultaneously by a protocol compiler. Each shared
/// allocation includes the standard Arc counters and trailing alignment. Invalid layouts
/// propagate to admission before the compiler allocates any part of the plan.
#[derive(Clone, Copy)]
pub struct PlanLayout(Option<usize>);

impl PlanLayout {
    /// Start with the allocation which will hold the final shared plan.
    pub fn shared<T>() -> Self {
        Self(Some(0)).shared_slice::<T>(1)
    }

    /// Include a device roster and each independently copied device name.
    pub fn devices<T>(items: &[CollectItem]) -> Self {
        items.iter().fold(
            Self::shared::<T>().array::<(i32, Arc<str>)>(items.len()),
            |layout, (device, _)| layout.shared_slice::<u8>(device.device_name().len()),
        )
    }

    /// Include one array with the given capacity.
    pub fn array<T>(self, count: usize) -> Self {
        Self(
            self.0
                .and_then(|n| n.checked_add(Layout::array::<T>(count).ok()?.size())),
        )
    }

    /// Include one Arc containing exactly this many elements, such as an Arc<str>.
    pub fn shared_slice<T>(self, count: usize) -> Self {
        Self(self.0.and_then(|n| {
            let values = Layout::array::<T>(count).ok()?;
            let (layout, _) = Layout::new::<[usize; 2]>().extend(values).ok()?;
            n.checked_add(layout.pad_to_align().size())
        }))
    }

    /// Validated aggregate byte count for retained and temporary storage.
    pub fn bytes(self) -> DriverResult<usize> {
        self.0.ok_or(DriverError::DataAdmission)
    }

    /// Reserve the full allocation set in the original host domain.
    pub fn reserve(self, budget: &ByteBudget) -> DriverResult<ByteLease> {
        budget
            .reserve(self.bytes()?)
            .ok_or(DriverError::DataAdmission)
    }
}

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
        let lease = PlanLayout::shared::<Self>().reserve(budget).ok()?;
        Some(Arc::new(Self { cache_key, lease }))
    }

    /// A passive driver returns complete missing coverage without constructing sample routes
    /// or retaining device names. The result keeps its original quota through host disposition.
    pub fn finish(&self, context: CollectionContext) -> DriverResult<CollectionOutcome> {
        context.remaining()?;
        let generation = context.identity.generation;
        if self.cache_key.session_generation.get() != generation.session_epoch.get() {
            return Err(DriverError::InvalidStateError(
                "Obsolete passive collection plan".into(),
            ));
        }
        let count = context.expected().len();
        let result_lease = PlanLayout(Some(0))
            .array::<PointCollectionResult>(count)
            .reserve(&context.plan.pending_budget)?;
        let mut coverage = Vec::new();
        coverage
            .try_reserve_exact(count)
            .map_err(|_| DriverError::DataAdmission)?;
        if coverage.capacity() != count {
            return Err(DriverError::DataAdmission);
        }
        coverage.extend(context.expected().iter().map(|p| PointCollectionResult {
            point_id: p.point_id,
            status: PointCollectionStatus::Missing,
        }));
        context.remaining()?;
        Ok(CollectionOutcome {
            identity: context.identity,
            data: Vec::new(),
            coverage,
            permits: Vec::new(),
            _materials: Vec::new(),
            plan_owner: context.plan,
            byte_quota: None,
            result_lease,
        })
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
