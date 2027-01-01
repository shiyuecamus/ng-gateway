//! Session-owned polling authority indexed by the installation's dense local slots.

use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use ng_gateway_sdk::ingress::IngressError;
use std::ops::Range;

/// Slot order follows canonical coverage, which need not follow device or page order.
/// A contiguous group retains only a range. A scattered group pays for every ordinal.
pub(super) struct BoundSlots {
    contiguous: Range<u32>,
    indexed: Buffer<u32>,
    required: usize,
}

impl BoundSlots {
    /// Consume validated, unique canonical identities once at binding time.
    pub(super) fn compile(
        budget: &ByteBudget,
        slots: impl ExactSizeIterator<Item = Result<u32, IngressError>>,
    ) -> Result<Self, IngressError> {
        let count = slots.len();
        let capacity = |_| IngressError::BudgetExceeded {
            scope: "collection metadata",
            limit: budget.limit(),
        };
        let mut contiguous = 0..0;
        let mut indexed = Buffer::default();
        let mut required = 0;
        for (ordinal, slot) in slots.enumerate() {
            let slot = slot?;
            let end = slot.checked_add(1).ok_or(IngressError::RevisionExhausted)?;
            required = required.max(end as usize);
            if ordinal == 0 {
                contiguous = slot..end;
            } else if indexed.is_empty() && slot == contiguous.end {
                contiguous.end = end;
            } else {
                if indexed.is_empty() {
                    indexed = Buffer::try_with_capacity(budget, count).map_err(capacity)?;
                    for previous in contiguous.by_ref() {
                        indexed.try_push_with(|| previous).map_err(capacity)?;
                    }
                }
                indexed.try_push_with(|| slot).map_err(capacity)?;
            }
        }
        Ok(Self {
            contiguous,
            indexed,
            required,
        })
    }

    /// Coverage index is independent of the producer's sample ordering.
    pub(super) fn get(&self, index: usize) -> Option<u32> {
        if self.indexed.is_empty() {
            self.contiguous.clone().nth(index)
        } else {
            self.indexed.get(index).copied()
        }
    }

    /// Visit the exact registered set without rescanning configuration or allocating.
    pub(super) fn iter(&self) -> impl Iterator<Item = u32> + Clone + '_ {
        self.contiguous.clone().chain(self.indexed.iter().copied())
    }
}

/// Zero is never an issued attempt. Topology publication and session replacement
/// clear this array under the same fence that governs every slot access.
#[derive(Debug)]
pub(super) struct CollectionFences {
    budget: ByteBudget,
    attempts: Buffer<u64>,
}

impl CollectionFences {
    /// No descriptors are allocated for a channel that never polls.
    pub(super) fn new(budget: &ByteBudget) -> Self {
        Self {
            budget: budget.clone(),
            attempts: Buffer::default(),
        }
    }

    /// A failed allocation preserves every existing claim. The bound maximum
    /// proves that the subsequent in-place writes are all in range.
    pub(super) fn register(
        &mut self,
        slots: &BoundSlots,
        attempt: u64,
        configured: impl FnOnce() -> usize,
    ) -> Result<(), IngressError> {
        if attempt == 0 {
            return Err(IngressError::Unavailable);
        }
        if slots.required > self.attempts.len() {
            let count = configured();
            if count < slots.required {
                return Err(IngressError::ObsoleteGeneration);
            }
            let next = Buffer::try_new(&self.budget, count, |index| {
                self.attempts.get(index).copied().unwrap_or(0)
            })
            .map_err(|_| IngressError::BudgetExceeded {
                scope: "collection fences",
                limit: self.budget.limit(),
            })?;
            self.attempts = next;
        }
        for local in slots.iter() {
            self.attempts[local as usize] = attempt;
        }
        Ok(())
    }

    /// A newer attempt, a push or a reset revokes the old writer.
    pub(super) fn is_current(&self, local: u32, attempt: u64) -> bool {
        attempt != 0 && self.attempts.get(local as usize) == Some(&attempt)
    }

    /// A rejection that began before this claim cannot revoke it.
    pub(super) fn issued_after(&self, local: u32, watermark: u64) -> bool {
        self.attempts
            .get(local as usize)
            .is_some_and(|id| *id > watermark)
    }

    /// Keep capacity until the actual owner retires.
    pub(super) fn invalidate(&mut self, local: u32) {
        if let Some(entry) = self.attempts.get_mut(local as usize) {
            *entry = 0;
        }
    }

    /// Drop the backing before its admission is returned.
    pub(super) fn clear(&mut self) {
        self.attempts = Buffer::default();
    }
}

#[cfg(test)]
mod tests {
    use super::{BoundSlots, CollectionFences};
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::ingress::IngressError;
    use std::{cell::Cell, error::Error, mem};

    fn plan(locals: &[u32]) -> Result<BoundSlots, Box<dyn Error>> {
        let memory = ByteBudget::try_new(ByteBudget::control_bytes()? + 8192)?;
        Ok(BoundSlots::compile(
            &memory,
            locals.iter().copied().map(Ok),
        )?)
    }

    #[test]
    fn canonical_coverage_can_cross_noncontiguous_device_ranges() -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024)?;
        let base = budget.used_bytes();
        let contiguous = BoundSlots::compile(&budget, (13..77).map(Ok))?;
        assert_eq!(budget.used_bytes(), base);
        assert_eq!(contiguous.get(63), Some(76));
        assert_eq!(contiguous.get(64), None);
        let order = [11, 12, 48, 7, 8];
        let scattered = BoundSlots::compile(&budget, order.into_iter().map(Ok))?;
        assert_eq!(budget.used_bytes() - base, mem::size_of_val(&order));
        assert!(scattered.iter().eq(order));
        for (ordinal, slot) in order.into_iter().enumerate() {
            assert_eq!(scattered.get(ordinal), Some(slot));
        }
        drop(scattered);
        assert_eq!(budget.used_bytes(), base);
        let pin = budget
            .reserve(budget.limit() - base - mem::size_of_val(&order) + 1)
            .ok_or("pin")?;
        assert!(matches!(
            BoundSlots::compile(&budget, order.into_iter().map(Ok)),
            Err(IngressError::BudgetExceeded { .. })
        ));
        drop(pin);
        assert_eq!(budget.used_bytes(), base);
        Ok(())
    }

    /// A failed merge preserves unrelated claims; admitted capacity remains reusable.
    #[test]
    fn growth_denial_is_atomic_and_existing_capacity_works_at_the_full_limit(
    ) -> Result<(), Box<dyn Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut fences = CollectionFences::new(&budget);
        fences.register(&plan(&[7, 9])?, 1, || 10)?;
        let retained = budget.used_bytes();
        let occupied = budget
            .reserve(budget.limit() - retained)
            .ok_or("remaining credit")?;
        assert!(matches!(
            fences.register(&plan(&[8, 9, 11])?, 2, || 12),
            Err(IngressError::BudgetExceeded {
                scope: "collection fences",
                ..
            })
        ));
        assert!(fences.is_current(7, 1));
        assert!(fences.is_current(9, 1));
        assert!(!fences.is_current(8, 2));
        assert!(!fences.is_current(11, 2));
        fences.register(&plan(&[9])?, 3, || 0)?;
        assert!(fences.is_current(7, 1));
        assert!(fences.is_current(9, 3));
        fences.invalidate(9);
        assert!(!fences.is_current(9, 3));
        assert!(!fences.is_current(9, 0));
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(occupied);
        fences.register(&plan(&[8, 9, 11])?, 4, || 12)?;
        assert!(fences.is_current(7, 1));
        for id in [8, 9, 11] {
            assert!(fences.is_current(id, 4));
        }
        fences.clear();
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        fences.register(&plan(&[12])?, 5, || 13)?;
        assert!(!fences.is_current(7, 1));
        assert!(fences.is_current(12, 5));
        drop(fences);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    /// Many separate groups share one configured descriptor allocation, even at full quota.
    #[test]
    fn distinct_groups_discover_configuration_once_and_reuse_it_at_full_quota(
    ) -> Result<(), Box<dyn Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8192).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut fences = CollectionFences::new(&budget);
        let discoveries = Cell::new(0usize);
        let configured = || {
            discoveries.set(discoveries.get() + 1);
            129
        };
        fences.register(&plan(&[128])?, 1, configured)?;
        let occupied = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("remaining quota")?;
        for id in (1..128).rev() {
            fences.register(&plan(&[id])?, 2, configured)?;
            assert!(fences.is_current(id, 2));
            assert_eq!(budget.used_bytes(), budget.limit());
        }
        assert_eq!(
            discoveries.get(),
            1,
            "each group rebuilt or scanned the channel configuration"
        );
        assert!(fences.is_current(128, 1));
        drop(occupied);
        fences.clear();
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
