//! Cross-request provider payloads and registry backing retain their original allocation domain.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_nodes::allocation::table::AdmittedTable;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    ByteString, EncodingResult, Error, StatusCode,
};
use std::{any::Any, collections::hash_map::RandomState, hash::BuildHasher};

/// A unique provider continuation retains both its actual concrete backing and original credit.
pub struct ContinuationPoint {
    payload: Box<dyn Any + Send + Sync + 'static>,
    /// The actual Box allocation retires before this separate storage charge.
    storage: Decoded<()>,
}

impl<T: Send + Sync + 'static> TryFrom<Decoded<T>> for ContinuationPoint {
    type Error = Error;

    fn try_from(value: Decoded<T>) -> EncodingResult<Self> {
        let scope = DecodeScope::new(value.allocation_budget());
        scope.reserve_array::<Decoded<T>>(1)?;
        Ok(Self {
            payload: Box::new(value),
            storage: scope.finish(()),
        })
    }
}

impl ContinuationPoint {
    /// Borrow the actual provider value without detaching its allocation owner.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.payload.downcast_ref::<Decoded<T>>().map(AsRef::as_ref)
    }

    /// Recover a typed owner, preserving the complete continuation on a type mismatch.
    pub fn take<T: Send + Sync + 'static>(self) -> Result<Decoded<T>, Self> {
        let Self { payload, storage } = self;
        match payload.downcast::<Decoded<T>>() {
            Ok(value) => {
                let value = *value;
                drop(storage);
                Ok(value)
            }
            Err(payload) => Err(Self { payload, storage }),
        }
    }

    /// Validate the domain before a runtime retains the provider state.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.storage.allocation_budget()
    }
}

/// A next-manager marker has no variable backing; its concrete box is still admitted.
pub(crate) struct EmptyContinuationPoint;

struct Entry<T> {
    hash: u64,
    key: Decoded<ByteString>,
    value: T,
}

/// All three Session registries share the canonical exact-layout admitted table owner.
pub(crate) struct ContinuationRegistry<T> {
    entries: AdmittedTable<Entry<T>>,
    hashes: RandomState,
    limit: usize,
}

/// Refused custom payloads remain owned until their caller has released the Session lock.
pub(crate) struct RejectedContinuation<T> {
    pub status: StatusCode,
    pub value: Option<T>,
}

/// The three concrete retained service states validate their intrinsic owners at publication.
pub(crate) trait ContinuationValue {
    fn is_admitted_by(&self, budget: &ByteBudget) -> bool;
}

impl ContinuationValue for ContinuationPoint {
    fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        ng_gateway_runtime::admission::ByteBudget::is_same_domain(self.allocation_budget(), budget)
    }
}

impl<T: ContinuationValue> ContinuationRegistry<T> {
    pub(crate) fn new(budget: &ByteBudget, limit: usize) -> Self {
        Self {
            entries: AdmittedTable::new(budget),
            hashes: RandomState::new(),
            limit,
        }
    }

    pub(crate) fn insert(
        &mut self,
        key: &ByteString,
        value: T,
    ) -> Result<(), RejectedContinuation<T>> {
        let mut pending = Some(value);
        let outcome = (|| {
            if !pending
                .as_ref()
                .is_some_and(|value| value.is_admitted_by(self.entries.allocation_budget()))
            {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Retained continuation belongs to another aggregate domain",
                ));
            }
            if self.limit != 0 && self.entries.len() >= self.limit {
                return Err(StatusCode::BadNoContinuationPoints.into());
            }
            let hash = self.hashes.hash_one(key.as_ref());
            if self
                .entries
                .find(hash, |entry| entry.key.as_ref() == key)
                .is_some()
            {
                // A token collision cannot replace a different live provider continuation.
                return Err(StatusCode::BadNoContinuationPoints.into());
            }
            let budget = self.entries.allocation_budget().clone();
            self.entries.insert_with(
                hash,
                |entry| entry.hash,
                || {
                    let scope = DecodeScope::new(&budget);
                    let admitted_key = key.try_clone(&scope)?;
                    let value = pending.take().ok_or_else(|| {
                        Error::new(
                            StatusCode::BadInternalError,
                            "Continuation insertion factory was invoked twice",
                        )
                    })?;
                    Ok(Entry {
                        hash,
                        key: scope.finish(admitted_key),
                        value,
                    })
                },
            )
        })();
        outcome.map_err(|error: Error| RejectedContinuation {
            status: error.status(),
            value: pending,
        })
    }

    pub(crate) fn remove(&mut self, key: &[u8]) -> Option<T> {
        let hash = self.hashes.hash_one(key);
        self.entries
            .remove(hash, |entry| entry.key.as_ref().as_ref() == key)
            .map(|entry| entry.value)
    }

    /// Detach every live entry without allocating cleanup storage at full quota.
    pub(crate) fn take_all(&mut self) -> Self {
        let empty = Self {
            entries: AdmittedTable::new(self.entries.allocation_budget()),
            hashes: self.hashes.clone(),
            limit: self.limit,
        };
        std::mem::replace(self, empty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_extraction_preserves_original_backing_and_exact_box_retirement(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8192).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        let mut bytes = scope.vector::<u8>(512)?;
        bytes.resize(512, 0xa5);
        let address = bytes.as_ptr();
        let point = ContinuationPoint::try_from(scope.finish(bytes))?;
        assert_eq!(
            point
                .get::<Vec<u8>>()
                .ok_or("provider type missing")?
                .as_ptr(),
            address
        );
        assert_eq!(
            budget.used_bytes(),
            512 + std::mem::size_of::<Decoded<Vec<u8>>>()
                + ByteBudget::control_bytes().expect("root layout")
        );
        let point = match point.take::<u32>() {
            Err(point) => point,
            Ok(_) => return Err("mismatched provider type was accepted".into()),
        };
        assert_eq!(
            budget.used_bytes(),
            512 + std::mem::size_of::<Decoded<Vec<u8>>>()
                + ByteBudget::control_bytes().expect("root layout")
        );
        let bytes = point
            .take::<Vec<u8>>()
            .map_err(|_| "actual provider type lost")?;
        assert_eq!(bytes.as_ptr(), address);
        assert_eq!(
            budget.used_bytes(),
            512 + ByteBudget::control_bytes().expect("root layout"),
            "freed Box metadata remained charged after typed transfer"
        );
        drop(bytes);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn registry_original_quota_refusal_collision_and_removal_keep_real_payload_ownership(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8192).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        let mut bytes = scope.vector::<u8>(512)?;
        bytes.resize(512, 0x75);
        let point = ContinuationPoint::try_from(scope.finish(bytes))?;
        let retained = budget.used_bytes();
        let key = ByteString::from(vec![0x57; 6]);
        let mut registry = ContinuationRegistry::new(&budget, 2);
        let full = budget
            .reserve(budget.limit() - retained)
            .ok_or("fill original domain")?;
        let mut rejected = match registry.insert(&key, point) {
            Err(rejected) => rejected,
            Ok(_) => {
                return Err("full original domain admitted retained continuation metadata".into())
            }
        };
        assert_eq!(rejected.status, StatusCode::BadEncodingLimitsExceeded);
        assert!(registry.remove(key.as_ref()).is_none());
        assert!(
            rejected.value.is_some(),
            "refusal dropped a custom capture inside the Session lock"
        );
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(full);
        let point = rejected.value.take().ok_or("refused provider owner lost")?;
        if let Err(rejected) = registry.insert(&key, point) {
            return Err(format!(
                "recovered original quota refused continuation: {}",
                rejected.status
            )
            .into());
        }
        let scope = DecodeScope::new(&budget);
        let duplicate = ContinuationPoint::try_from(scope.finish(17_u32))?;
        let rejected = registry
            .insert(&key, duplicate)
            .err()
            .ok_or("token collision replaced live state")?;
        assert_eq!(rejected.status, StatusCode::BadNoContinuationPoints);
        drop(rejected);
        let point = registry
            .remove(key.as_ref())
            .ok_or("accepted provider owner disappeared")?;
        assert_eq!(
            point
                .get::<Vec<u8>>()
                .ok_or("stored provider type changed")?
                .len(),
            512
        );
        assert!(registry.remove(key.as_ref()).is_none());
        drop(point);
        assert!(
            budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"),
            "removed rows returned still-live table capacity credit"
        );
        drop(registry);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
