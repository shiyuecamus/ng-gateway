//! Original-domain callback registrations retire user captures outside the registry lock.

use std::{
    collections::hash_map::RandomState,
    hash::BuildHasher,
    sync::atomic::{AtomicBool, Ordering},
};

use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::sync::RwLock;
use opcua_nodes::allocation::table::AdmittedTable;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope, Decoded},
    EncodingResult, Error, NodeId, StatusCode,
};

/// A real resident key and a shared callback whose allocation credit follows every observer.
struct Registration<C: ?Sized> {
    key: Decoded<NodeId>,
    callback: SharedDecoded<Box<C>>,
}

/// Three native callback kinds use the same admitted key/table/last-observer invariant.
pub(crate) struct CallbackRegistry<C: ?Sized> {
    values: RwLock<AdmittedTable<Registration<C>>>,
    hashes: RandomState,
    budget: ByteBudget,
    closed: AtomicBool,
}

impl<C: ?Sized> CallbackRegistry<C> {
    /// Bind empty inline registry state to the original server domain without allocating buckets.
    pub(crate) fn new(budget: &ByteBudget) -> Self {
        Self {
            values: RwLock::new(AdmittedTable::new(budget)),
            hashes: RandomState::new(),
            budget: budget.clone(),
            closed: AtomicBool::new(false),
        }
    }

    /// Closed application admission cannot be reopened on a retired server incarnation.
    pub(crate) fn ensure_open(&self) -> EncodingResult<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::new(
                StatusCode::BadInvalidState,
                "Callback registry has stopped",
            ));
        }
        Ok(())
    }

    /// Revoke registration before draining actual capture owners outside the write lock.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let retired = {
            let mut values = self.values.write();
            std::mem::replace(&mut *values, AdmittedTable::new(&self.budget))
        };
        drop(retired);
    }

    /// Borrow the authority admitting the concrete callback Box and its shared header.
    pub(crate) fn allocation_budget(&self) -> &ByteBudget {
        &self.budget
    }

    /// Snapshot the actual shared callback; invocation happens after the read lock retires.
    pub(crate) fn get(&self, key: &NodeId) -> Option<SharedDecoded<Box<C>>> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        self.values
            .read()
            .find(self.hashes.hash_one(key), |old| old.key.as_ref() == key)
            .map(|old| old.callback.clone())
    }

    /// Prepare keys and growth before publication; replacement destructors execute outside locks.
    pub(crate) fn insert(
        &self,
        key: &NodeId,
        callback: SharedDecoded<Box<C>>,
    ) -> EncodingResult<()> {
        self.ensure_open()?;
        if !callback.is_admitted_by(&self.budget) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Callback belongs to another allocation domain",
            ));
        }
        let hash = self.hashes.hash_one(key);
        let mut staged_callback = Some(callback);
        let replaced = {
            let mut values = self.values.write();
            self.ensure_open()?;
            values
                .find_mut(hash, |old| old.key.as_ref() == key)
                .map(|old| {
                    staged_callback
                        .take()
                        .map(|callback| std::mem::replace(&mut old.callback, callback))
                })
        };
        if let Some(replaced) = replaced {
            let replaced = replaced.ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Callback staging owner was already consumed during replacement",
                )
            })?;
            drop(replaced);
            return Ok(());
        }
        let callback = staged_callback.take().ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Callback staging owner is absent",
            )
        })?;
        let mut candidate = Some(Registration {
            key: Decoded::cloned(key, DecodeScope::new(&self.budget))?,
            callback,
        });
        let mut retired = None;
        let result = {
            let mut values = self.values.write();
            self.ensure_open()?;
            if let Some(old) = values.find_mut(hash, |old| old.key.as_ref() == key) {
                candidate
                    .take()
                    .map(|value| {
                        retired = Some(std::mem::replace(old, value));
                    })
                    .ok_or_else(|| {
                        Error::new(
                            StatusCode::BadInternalError,
                            "Callback candidate is absent during replacement",
                        )
                    })
            } else {
                (|| {
                    let limit = self.budget.limit() / std::mem::size_of::<Registration<C>>();
                    if values.len() >= limit {
                        return Err(Error::new(
                            StatusCode::BadEncodingLimitsExceeded,
                            "Callback registration count exceeds original admission",
                        ));
                    }
                    // Reserve while the candidate remains in its outer owner on every error path.
                    values.reserve(1, |value| self.hashes.hash_one(value.key.as_ref()))?;
                    values.insert_with(
                        hash,
                        |value| self.hashes.hash_one(value.key.as_ref()),
                        || {
                            candidate.take().ok_or_else(|| {
                                Error::new(
                                    StatusCode::BadInternalError,
                                    "Callback candidate is already consumed",
                                )
                            })
                        },
                    )
                })()
            }
        };
        drop(candidate);
        drop(retired);
        result
    }
}
