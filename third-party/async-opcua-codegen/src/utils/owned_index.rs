//! Complete-entry identity indices retain original owners and logical data-slot reservations.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::context::GenerationContext,
};
use hashbrown::HashTable;
use ng_gateway_runtime::admission::ByteLease;
use std::{
    alloc::Layout,
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hash},
    mem,
};

/// Keys, payload owners and values occupy one admitted table; identity can never be mutated in place.
pub(crate) struct OwnedIndex<K, V> {
    /// First field: entries and table backing retire before the allocation charge.
    table: HashTable<(K, V)>,
    /// Per-index keyed hashing protects untrusted source identities without changing their equality.
    hasher: RandomState,
    /// Original cancellation/deadline/aggregate domain, never recreated on a cache retry.
    context: GenerationContext,
    /// Retains explicit logical entry capacity, excluding private bucket/control allocation.
    backing: ByteLease,
    /// Number of complete key/value slots reserved by this original generation.
    reserved_entries: usize,
}
impl<K: Eq + Hash, V> OwnedIndex<K, V> {
    /// Create an allocation-free index under its original generation authority.
    pub(crate) fn new(context: GenerationContext) -> Self {
        let backing = ByteLease::new(context.budget.clone());
        Self {
            table: HashTable::new(),
            hasher: RandomState::new(),
            context,
            backing,
            reserved_entries: 0,
        }
    }
    /// Original authority for dependent indices, preserving the same deadline and signal.
    pub(crate) fn context(&self) -> &GenerationContext {
        &self.context
    }
    /// Number of complete retained identities.
    pub(crate) fn len(&self) -> usize {
        self.table.len()
    }
    /// Whether this owner retains no logical entries.
    pub(crate) fn is_empty(&self) -> bool {
        self.table.is_empty()
    }
    /// Borrow a value while its identity and actual allocation owners remain in this index.
    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.table
            .find(self.hasher.hash_one(key), |entry| entry.0 == *key)
            .map(|entry| &entry.1)
    }
    /// Whether a complete equal identity exists; a matching hash alone is insufficient.
    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }
    /// Borrow complete immutable identities and values without detaching any owner.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.table.iter().map(|entry| (&entry.0, &entry.1))
    }

    /// Reserve a complete logical entry before the native index can accept new data.
    /// Hashbrown bucket/control layout and its internal rehash peak are deliberately unmeasured.
    fn reserve_one(&mut self) -> Result<(), CodeGenError> {
        self.context.check()?;
        let required = self.table.len().checked_add(1).ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputLimit("identity index count"))
        })?;
        let reserved = self.reserved_entries.max(required);
        let bytes = Layout::array::<(K, V)>(reserved)
            .map_err(|_| {
                CodeGenError::new(CodeGenErrorKind::InputLimit("identity entry data capacity"))
            })?
            .size();
        let old = self.backing.bytes();
        let additional = bytes.checked_sub(old).ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "identity entry reservation",
            ))
        })?;
        if !self.backing.grow(additional) {
            return Err(CodeGenError::new(CodeGenErrorKind::Quota));
        }
        if self
            .table
            .try_reserve(1, |entry| self.hasher.hash_one(&entry.0))
            .is_err()
        {
            if !self.backing.shrink_to(old) {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "identity entry reservation rollback",
                )));
            }
            return Err(CodeGenError::new(CodeGenErrorKind::Quota));
        }
        self.reserved_entries = reserved;
        self.context.check()
    }
    /// Replace only the value of an existing identity; its original key owner stays attached.
    pub(crate) fn try_insert(&mut self, key: K, value: V) -> Result<Option<V>, CodeGenError> {
        self.context.check()?;
        let hash = self.hasher.hash_one(&key);
        self.context.check()?;
        if let Some(entry) = self.table.find_mut(hash, |entry| entry.0 == key) {
            return Ok(Some(mem::replace(&mut entry.1, value)));
        }
        self.reserve_one()?;
        self.context.check()?;
        self.table
            .insert_unique(hash, (key, value), |entry| self.hasher.hash_one(&entry.0));
        Ok(None)
    }
    /// Initialize one value only after backing admission; no mutable key handle escapes.
    pub(crate) fn get_or_insert_with(
        &mut self,
        key: K,
        make: impl FnOnce() -> V,
    ) -> Result<&mut V, CodeGenError> {
        self.context.check()?;
        let hash = self.hasher.hash_one(&key);
        if self.table.find(hash, |entry| entry.0 == key).is_none() {
            self.reserve_one()?;
            let value = make();
            self.context.check()?;
            return Ok(&mut self
                .table
                .insert_unique(hash, (key, value), |entry| self.hasher.hash_one(&entry.0))
                .into_mut()
                .1);
        }
        self.context.check()?;
        self.table
            .find_mut(hash, |entry| entry.0 == key)
            .map(|entry| &mut entry.1)
            .ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "identity index occupied entry disappeared",
                ))
            })
    }
    /// Remove the complete identity, retaining table backing while releasing only destroyed payload owners.
    pub(crate) fn try_remove(&mut self, key: &K) -> Result<Option<V>, CodeGenError> {
        self.context.check()?;
        let hash = self.hasher.hash_one(key);
        self.context.check()?;
        match self.table.find_entry(hash, |entry| entry.0 == *key) {
            Ok(entry) => {
                let ((key, value), _) = entry.remove();
                drop(key);
                Ok(Some(value))
            }
            Err(_) => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::OwnedIndex;
    use crate::{
        error::CodeGenErrorKind,
        input::{context::GenerationContext, namespaces::NamespaceUri},
        utils::{
            identity::IdentityValue,
            node_id::{ModelNodeId, NodeIdVariant},
        },
    };
    use ng_gateway_runtime::{admission::ByteBudget, cancellation::Cancellation};
    use std::{
        hash::{Hash, Hasher},
        time::{Duration, Instant},
    };

    fn context() -> Result<(GenerationContext, ByteBudget, Cancellation), Box<dyn std::error::Error>>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let cancellation = Cancellation::scope(None, budget.clone())?;
        let context = GenerationContext::new(
            budget.clone(),
            cancellation.clone(),
            Instant::now() + Duration::from_secs(60),
        )?;
        Ok((context, budget, cancellation))
    }
    #[test]
    fn new_identity_entry_rejection_keeps_values_then_original_quota_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (context, budget, cancellation) = context()?;
        let baseline = budget.used_bytes();
        let mut index = OwnedIndex::new(context);
        for n in 0..8u32 {
            index.try_insert(n, n + 10)?;
        }
        let old = index.backing.bytes();
        let entry_bytes = std::mem::size_of::<(u32, u32)>();
        let competitor = budget
            .reserve(budget.limit() - budget.used_bytes() - (entry_bytes - 1))
            .ok_or("competing original-domain owner")?;
        let held = budget.used_bytes();
        assert!(matches!(
            index.try_insert(8, 999).as_ref().err().map(|e| e.kind()),
            Some(CodeGenErrorKind::Quota)
        ));
        assert_eq!(index.len(), 8);
        assert_eq!(index.get(&0), Some(&10));
        assert_eq!(budget.used_bytes(), held);
        drop(competitor);
        assert!(index.try_insert(8, 999)?.is_none());
        assert_eq!(index.get(&8), Some(&999));
        assert_eq!(budget.used_bytes(), baseline + old + entry_bytes);
        drop(index);
        assert_eq!(budget.used_bytes(), baseline);
        drop(cancellation);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    #[derive(PartialEq, Eq)]
    struct Collision(u32);
    impl Hash for Collision {
        fn hash<H: Hasher>(&self, state: &mut H) {
            0u8.hash(state);
        }
    }
    #[test]
    fn equal_hashes_do_not_merge_distinct_complete_identities(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (context, budget, cancellation) = context()?;
        let mut index = OwnedIndex::new(context);
        for value in 0..128 {
            assert!(index.try_insert(Collision(value), value)?.is_none());
        }
        assert_eq!(index.len(), 128);
        for value in 0..128 {
            assert_eq!(index.get(&Collision(value)), Some(&value));
        }
        for value in (0..128).step_by(2) {
            assert_eq!(index.try_remove(&Collision(value))?, Some(value));
        }
        for value in 128..256 {
            index.try_insert(Collision(value), value)?;
        }
        for value in (1..128).step_by(2) {
            assert_eq!(index.get(&Collision(value)), Some(&value));
        }
        drop(index);
        drop(cancellation);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    #[test]
    fn replace_remove_and_index_drop_keep_last_external_identity_owner_admitted(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (context, budget, cancellation) = context()?;
        let baseline = budget.used_bytes();
        let id = ModelNodeId {
            namespace: NamespaceUri::Standard,
            value: NodeIdVariant::String(IdentityValue::text("original payload", &context)?),
        };
        let payload = budget.used_bytes() - baseline;
        let mut index = OwnedIndex::new(context.clone());
        index.try_insert(id.clone(), 1)?;
        let held = budget.used_bytes();
        let equivalent = ModelNodeId {
            namespace: NamespaceUri::Standard,
            value: NodeIdVariant::String(IdentityValue::text("original payload", &context)?),
        };
        assert!(budget.used_bytes() > held);
        assert_eq!(index.try_insert(equivalent, 2)?, Some(1));
        assert_eq!(budget.used_bytes(), held);
        assert_eq!(index.try_remove(&id)?, Some(2));
        assert_eq!(budget.used_bytes(), held);
        index.try_insert(id.clone(), 3)?;
        let observer = index.iter().next().ok_or("missing identity")?.0.clone();
        drop(id);
        drop(index);
        assert_eq!(budget.used_bytes(), baseline + payload);
        drop(observer);
        assert_eq!(budget.used_bytes(), baseline);
        drop(context);
        drop(cancellation);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    #[test]
    fn original_cancellation_rejects_every_mutation_without_replacing_valid_state(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (context, budget, cancellation) = context()?;
        let mut index = OwnedIndex::new(context);
        index.try_insert(1u32, 10u32)?;
        let held = budget.used_bytes();
        cancellation.cancel();
        assert!(matches!(
            index.try_insert(1, 20).as_ref().err().map(|e| e.kind()),
            Some(CodeGenErrorKind::Cancelled)
        ));
        assert!(matches!(
            index
                .get_or_insert_with(2, || 20)
                .as_ref()
                .err()
                .map(|e| e.kind()),
            Some(CodeGenErrorKind::Cancelled)
        ));
        assert!(matches!(
            index.try_remove(&1).as_ref().err().map(|e| e.kind()),
            Some(CodeGenErrorKind::Cancelled)
        ));
        assert_eq!(index.get(&1), Some(&10));
        assert_eq!(index.len(), 1);
        assert_eq!(budget.used_bytes(), held);
        drop(index);
        drop(cancellation);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    #[test]
    fn original_fixed_deadline_rejects_publication_and_keeps_existing_state(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (context, budget, cancellation) = context()?;
        drop(context);
        let deadline = Instant::now() + Duration::from_millis(500);
        let context = GenerationContext::new(budget.clone(), cancellation.clone(), deadline)?;
        let mut index = OwnedIndex::new(context);
        index.try_insert(1u32, 10u32)?;
        std::thread::sleep(
            deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(5),
        );
        assert!(matches!(
            index.try_insert(1, 20).as_ref().err().map(|e| e.kind()),
            Some(CodeGenErrorKind::Deadline)
        ));
        assert_eq!(index.get(&1), Some(&10));
        drop(index);
        drop(cancellation);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    #[test]
    fn previously_reserved_identity_slots_reuse_original_data_quota(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (context, budget, cancellation) = context()?;
        let mut index = OwnedIndex::new(context);
        for value in 0..56 {
            index.try_insert(Collision(value), value)?;
        }
        for value in 0..40 {
            assert_eq!(index.try_remove(&Collision(value))?, Some(value));
        }
        let held = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("competing owner")?;
        let charged = budget.used_bytes();
        index.try_insert(Collision(999), 999)?;
        assert_eq!(index.get(&Collision(999)), Some(&999));
        assert_eq!(budget.used_bytes(), charged);
        for value in 40..56 {
            assert_eq!(index.get(&Collision(value)), Some(&value));
        }
        drop(held);
        drop(index);
        drop(cancellation);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
