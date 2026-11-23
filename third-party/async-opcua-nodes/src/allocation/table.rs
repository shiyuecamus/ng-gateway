//! Resident values retain original-domain data-slot reservations and independent payload owners.

use hashbrown::HashTable;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{EncodingResult, Error, StatusCode};
use std::{fmt, mem};

/// Reserve logical `T` slots before native insertion and retain their original domain.
/// Private bucket/control bytes and native rehash peaks are not measured by this lease.
pub struct AdmittedTable<T> {
    pub(crate) table: HashTable<T>,
    pub(crate) lease: ByteLease,
}

/// An exclusively borrowed table and its completely admitted incoming storage.
/// No caller can consume its reserved slots before the actual commit.
#[must_use = "Dropping the preparation preserves existing table values"]
pub struct PreparedTableUpsert<'a, T, H, E> {
    table: &'a mut AdmittedTable<T>,
    values: opcua_types::admission::buffer::StagedVec<T>,
    hash_value: H,
    equivalent: E,
}

impl<T, H: Fn(&T) -> u64, E: Fn(&T, &T) -> bool> PreparedTableUpsert<'_, T, H, E> {
    /// Publish known unique incoming keys without another reservation or fallible factory.
    /// Equivalent replacement keys must retain the same hash as their resident key.
    pub fn commit(self) {
        let Self {
            table,
            values,
            hash_value,
            equivalent,
        } = self;
        for value in values {
            let hash = hash_value(&value);
            if let Some(old) = table.table.find_mut(hash, |old| equivalent(old, &value)) {
                *old = value;
            } else {
                table.table.insert_unique(hash, value, &hash_value);
            }
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for AdmittedTable<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AdmittedTable")
            .field("table", &self.table)
            .field("retained_bytes", &self.lease.bytes())
            .finish()
    }
}

impl<T> AdmittedTable<T> {
    /// Admit incoming data slots while retaining exclusive table ownership.
    /// Callers validate incoming key uniqueness before committing correlated state.
    pub fn prepare_upsert_staged<H: Fn(&T) -> u64, E: Fn(&T, &T) -> bool>(
        &mut self,
        values: opcua_types::admission::buffer::StagedVec<T>,
        hash_value: H,
        equivalent: E,
    ) -> EncodingResult<PreparedTableUpsert<'_, T, H, E>> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            values.allocation_budget(),
            self.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Resident replacement belongs to another allocation domain",
            ));
        }
        let additional = values
            .as_slice()
            .iter()
            .filter(|value| {
                self.table
                    .find(hash_value(value), |old| equivalent(old, value))
                    .is_none()
            })
            .count();
        self.reserve(additional, &hash_value)?;
        Ok(PreparedTableUpsert {
            table: self,
            values,
            hash_value,
            equivalent,
        })
    }

    /// Bind an empty table to the original aggregate domain without allocating buckets.
    pub fn new(budget: &ByteBudget) -> Self {
        Self {
            table: HashTable::new(),
            lease: ByteLease::new(budget.clone()),
        }
    }

    /// Admit logical data slots before native growth; each value owns its variable payload.
    /// Reservations survive deletion for reuse and retire with this table. Native bucket/control
    /// allocation and internal rehash peaks are deliberately outside this data-slot measure.
    pub fn reserve(&mut self, additional: usize, hash: impl Fn(&T) -> u64) -> EncodingResult<()> {
        let required = self.table.len().checked_add(additional).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Admitted table count overflow",
            )
        })?;
        let old_credit = self.lease.bytes();
        let bytes = required
            .checked_mul(mem::size_of::<T>())
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "Admitted table data-slot size overflow",
                )
            })?
            .max(old_credit);
        if !self.lease.grow(bytes - old_credit) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Resident data slots exceed original admission",
            ));
        }
        if self.table.try_reserve(additional, hash).is_err() {
            if !self.lease.shrink_to(old_credit) {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "Resident data-slot reservation rollback is inconsistent",
                ));
            }
            return Err(Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot reserve resident table",
            ));
        }
        Ok(())
    }
}

impl<T> AdmittedTable<T> {
    /// Borrow the aggregate domain retained by these resident data slots.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.lease.budget()
    }

    /// Find a value without detaching either its backing or the table's storage guard.
    pub fn find(&self, hash: u64, equivalent: impl FnMut(&T) -> bool) -> Option<&T> {
        self.table.find(hash, equivalent)
    }

    /// Mutate a stored value while the table retains exclusive storage ownership.
    /// Callers must preserve the lookup key's hash, as required by HashTable.
    pub fn find_mut(&mut self, hash: u64, equivalent: impl FnMut(&T) -> bool) -> Option<&mut T> {
        self.table.find_mut(hash, equivalent)
    }

    /// Borrow every resident value while retaining its real table allocation.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.table.iter()
    }

    /// Number of currently resident values; admitted slots remain available after deletion.
    pub fn len(&self) -> usize {
        self.table.len()
    }

    /// Whether the table contains any values, independent of its retained backing.
    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// Retire selected payload owners while retaining reusable data-slot reservations.
    /// The predicate cannot access or replace the allocation owner.
    pub fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
        self.table.retain(|value| keep(value));
    }

    /// Admit a data slot before invoking the actual payload factory.
    /// The caller has already established key uniqueness under exclusive ownership.
    pub fn insert_with(
        &mut self,
        hash: u64,
        hash_value: impl Fn(&T) -> u64,
        build: impl FnOnce() -> EncodingResult<T>,
    ) -> EncodingResult<()> {
        self.reserve(1, &hash_value)?;
        let value = build()?;
        self.table.insert_unique(hash, value, hash_value);
        Ok(())
    }

    /// Admit the complete known batch before moving any independently owned values.
    /// StagedVec owns only its vector capacity; each T retains its own payload admission.
    /// After reserve succeeds, this operation has no fallible allocation or callback factory.
    pub fn append_staged(
        &mut self,
        values: opcua_types::admission::buffer::StagedVec<T>,
        hash_value: impl Fn(&T) -> u64,
    ) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            values.allocation_budget(),
            self.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Resident batch belongs to another allocation domain",
            ));
        }
        self.reserve(values.as_slice().len(), &hash_value)?;
        for value in values {
            self.table
                .insert_unique(hash_value(&value), value, &hash_value);
        }
        Ok(())
    }

    /// Remove a resident value while retaining its reusable data-slot reservation.
    pub fn remove(&mut self, hash: u64, equivalent: impl FnMut(&T) -> bool) -> Option<T> {
        self.table
            .find_entry(hash, equivalent)
            .ok()
            .map(|entry| entry.remove().0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn resident_batch_quota_failure_preserves_old_rows_before_any_publication() -> EncodingResult<()>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut table = AdmittedTable::<u32>::new(&budget);
        for value in 0..3 {
            table.insert_with(u64::from(value), |value| u64::from(*value), || Ok(value))?;
        }
        let scope = opcua_types::admission::DecodeScope::new(&budget);
        let mut values = opcua_types::admission::buffer::StagedVec::new(&scope, 4)?;
        values.fill_with(4, || Ok(42))?;
        let held = budget.used_bytes();
        let pressure = budget.reserve(budget.limit() - held).ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Cannot fill resident batch test domain",
            )
        })?;
        assert!(
            matches!(table.append_staged(values, |value| u64::from(*value)), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(table.len(), 3);
        for value in 0..3 {
            assert_eq!(
                table.find(u64::from(value), |entry| *entry == value),
                Some(&value)
            );
        }
        drop(pressure);
        drop(table);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn resident_table_admits_slot_before_payload_factory() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut table = AdmittedTable::<usize>::new(&budget);
        let called = Cell::new(false);
        let result = table.insert_with(
            0,
            |_| 0,
            || {
                called.set(true);
                Ok(42)
            },
        );
        assert!(
            matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert!(!called.get());
        assert!(table.is_empty());
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
}
