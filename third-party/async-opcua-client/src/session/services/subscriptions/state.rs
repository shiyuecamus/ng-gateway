use super::acknowledgements::Acknowledgements;
use super::revision::SubscriptionRevision;
use crate::publication::PublicationDemand;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::sync::Mutex;
use opcua_nodes::allocation::table::AdmittedTable;
use opcua_types::admission::{DecodeScope, Decoded};
use opcua_types::{EncodingResult, Error, StatusCode};
use std::{
    collections::hash_map::RandomState,
    hash::BuildHasher,
    time::{Duration, Instant},
};

use opcua_types::{MonitoringMode, NotificationMessage};

use super::{
    ItemModificationSnapshot, MonitoredItemId, PreparedItemModification, TempMonitoredItem,
};
use opcua_types::admission::{buffer::StagedVec, shared::SharedDecoded};

use super::{CreateMonitoredItem, Subscription};

/// State containing all known subscriptions in the session.
pub struct SubscriptionState {
    pub(crate) acknowledgements: Acknowledgements,
    keep_alive_timeout: Option<Duration>,
    last_publish: Instant,
    min_publish_interval: Duration,
    publication: SharedDecoded<PublicationDemand>,
    pub(super) subscriptions: AdmittedTable<Subscription>,
    pub(super) recovering: bool,
    pub(super) hashes: RandomState,
    next_temp_id: Option<u32>,
    pub(super) allocation_budget: ByteBudget,
}

impl SubscriptionState {
    /// Create a new subscription state.
    ///
    /// # Arguments
    ///
    /// * `min_publishing_interval` - The minimum accepted publishing interval, any lower values
    ///   will be set to this.
    pub(crate) fn new(
        min_publish_interval: Duration,
        publication: SharedDecoded<PublicationDemand>,
        budget: &ByteBudget,
        acknowledgement_limit: usize,
    ) -> Self {
        Self {
            acknowledgements: Acknowledgements::new(budget, acknowledgement_limit),
            keep_alive_timeout: None,
            last_publish: Instant::now() - min_publish_interval,
            min_publish_interval,
            publication,
            subscriptions: AdmittedTable::new(budget),
            recovering: false,
            hashes: RandomState::new(),
            next_temp_id: Some(0),
            allocation_budget: budget.clone(),
        }
    }

    /// Managed changes cannot mutate the desired snapshot or publish a partial recovery.
    pub(super) fn ensure_available(&self) -> EncodingResult<()> {
        if self.recovering {
            Err(Error::new(
                StatusCode::BadInvalidState,
                "Subscription recovery is not fully published",
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn next_publish_time(&self) -> Option<Instant> {
        if self.subscriptions.is_empty() {
            return None;
        }

        let active = self
            .subscriptions
            .iter()
            .filter(|s| s.publishing_enabled())
            .map(|s| s.publishing_interval().max(self.min_publish_interval))
            .min();
        let interval = match (active, self.keep_alive_timeout) {
            (Some(active), Some(keepalive)) => Some(active.min(keepalive)),
            (active, keepalive) => active.or(keepalive),
        };
        interval.and_then(|interval| self.last_publish.checked_add(interval))
    }

    pub(crate) fn set_last_publish(&mut self) {
        self.last_publish = Instant::now();
    }

    /// Snapshot exact resident IDs under the original pool before allocating their backing.
    pub fn subscription_ids(&self) -> EncodingResult<Decoded<Vec<u32>>> {
        let scope = DecodeScope::new(&self.allocation_budget);
        let mut ids = scope.vector::<u32>(self.subscriptions.len())?;
        ids.extend(self.subscriptions.iter().map(Subscription::subscription_id));
        Ok(scope.finish(ids))
    }

    /// Check whether a server ID belongs to this actual resident cache.
    pub fn subscription_exists(&self, subscription_id: u32) -> bool {
        self.subscriptions
            .find(self.hashes.hash_one(subscription_id), |sub| {
                sub.subscription_id == subscription_id
            })
            .is_some()
    }

    /// Borrow a resident subscription without detaching its storage credit.
    pub fn get(&self, subscription_id: u32) -> Option<&Subscription> {
        self.subscriptions
            .find(self.hashes.hash_one(subscription_id), |sub| {
                sub.subscription_id == subscription_id
            })
    }

    /// Get the number of subscriptions.
    pub fn len(&self) -> usize {
        self.subscriptions.len()
    }

    /// Get the number of subscriptions that have publishing enabled.
    pub fn len_active(&self) -> usize {
        self.subscriptions
            .iter()
            .filter(|s| s.publishing_enabled)
            .count()
    }

    /// Install one actual subscription with admission and callback retirement owned across the lock boundary.
    /// Duplicate IDs are refused without replacing a live callback. Rejected captures retire after unlocking.
    pub fn install(lock: &Mutex<Self>, subscription: Subscription) -> EncodingResult<()> {
        // This pending ownership transition is declared before the guard and never exposes a fallback model.
        let mut pending = Some(subscription);
        let mut state = lock.lock();
        state.ensure_available()?;
        let incoming = pending.as_ref().ok_or(StatusCode::BadInternalError)?;
        let id = incoming.subscription_id;
        if id == 0 {
            return Err(Error::from(StatusCode::BadSubscriptionIdInvalid));
        }
        if state.subscription_exists(id) {
            return Err(Error::new(
                StatusCode::BadInvalidState,
                "Subscription ID already belongs to a live owner",
            ));
        }
        if incoming.monitored_items.iter().any(|entry| {
            !entry
                .item
                .properties
                .is_admitted_by(&state.allocation_budget)
        }) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Subscription metadata belongs to another domain",
            ));
        }
        if !incoming.callback.is_admitted_by(&state.allocation_budget) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Subscription callback belongs to another original domain",
            ));
        }
        let hashes = state.hashes.clone();
        state.subscriptions.insert_with(
            hashes.hash_one(id),
            |subscription| hashes.hash_one(subscription.subscription_id),
            || {
                pending.take().ok_or_else(|| {
                    Error::new(
                        StatusCode::BadInternalError,
                        "Subscription installation already consumed",
                    )
                })
            },
        )?;
        state.set_keep_alive_timeout();
        state.update_publish_limits();
        Ok(())
    }

    /// Publish one fully validated revision without partially changing cache or demand.
    pub(crate) fn modify_subscription(
        &mut self,
        subscription_id: u32,
        revision: SubscriptionRevision,
        max_notifications_per_publish: u32,
        priority: u8,
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        revision.ensure_schedulable(self.last_publish)?;
        let subscription = self
            .subscriptions
            .find_mut(self.hashes.hash_one(subscription_id), |subscription| {
                subscription.subscription_id == subscription_id
            })
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadSubscriptionIdInvalid,
                    "Subscription disappeared before revision publication",
                )
            })?;
        subscription.set_publishing_interval(revision.publishing_interval);
        subscription.set_lifetime_count(revision.lifetime_count);
        subscription.set_max_keep_alive_count(revision.max_keep_alive_count);
        subscription.set_max_notifications_per_publish(max_notifications_per_publish);
        subscription.set_priority(priority);
        self.set_keep_alive_timeout();
        self.update_publish_limits();
        Ok(())
    }

    pub(crate) fn delete_subscription(&mut self, subscription_id: u32) -> Option<Subscription> {
        let subscription = self
            .subscriptions
            .remove(self.hashes.hash_one(subscription_id), |subscription| {
                subscription.subscription_id == subscription_id
            });
        self.acknowledgements.remove_subscription(subscription_id);
        if self.subscriptions.is_empty() {
            self.acknowledgements.reset();
        }
        self.set_keep_alive_timeout();
        self.update_publish_limits();
        subscription
    }

    pub(crate) fn set_publishing_mode(
        &mut self,
        subscription_ids: &[u32],
        publishing_enabled: bool,
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        subscription_ids.iter().for_each(|subscription_id| {
            if let Some(ref mut subscription) = self
                .subscriptions
                .find_mut(self.hashes.hash_one(*subscription_id), |subscription| {
                    subscription.subscription_id == *subscription_id
                })
            {
                subscription.set_publishing_enabled(publishing_enabled);
            }
        });
        self.update_publish_limits();
        Ok(())
    }

    pub(super) fn insert_monitored_items(
        &mut self,
        subscription_id: u32,
        pending: &[TempMonitoredItem],
        items: StagedVec<CreateMonitoredItem>,
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        let subscription = self
            .subscriptions
            .find_mut(self.hashes.hash_one(subscription_id), |subscription| {
                subscription.subscription_id == subscription_id
            })
            .ok_or(StatusCode::BadSubscriptionIdInvalid)?;
        for pending in pending {
            let key = MonitoredItemId::Temporary(pending.temp_id);
            if !subscription
                .monitored_items
                .find(subscription.index_hashes.hash_one(key), |entry| {
                    entry.key == key
                })
                .map(|entry| &entry.item)
                .is_some_and(|item| SharedDecoded::ptr_eq(&item.properties, &pending.properties))
                || subscription
                    .client_handles
                    .find(
                        subscription.index_hashes.hash_one(pending.client_handle),
                        |value| value.handle == pending.client_handle,
                    )
                    .map(|value| &value.key)
                    != Some(&key)
            {
                return Err(Error::new(
                    StatusCode::BadInvalidState,
                    "Temporary creation owner was replaced",
                ));
            }
        }
        subscription.insert_monitored_items(items)
    }

    /// Snapshot only accepted original immutable owners without cloning any payload under the lock.
    pub(super) fn snapshot_item_modifications(
        &self,
        id: u32,
        requested: &[opcua_types::MonitoredItemModifyRequest],
        snapshots: &mut StagedVec<ItemModificationSnapshot>,
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        let subscription = self
            .subscriptions
            .find(self.hashes.hash_one(id), |subscription| {
                subscription.subscription_id == id
            })
            .ok_or(StatusCode::BadSubscriptionIdInvalid)?;
        for (index, request) in requested.iter().enumerate() {
            if let Some(item) = subscription
                .monitored_items
                .find(
                    subscription
                        .index_hashes
                        .hash_one(MonitoredItemId::Server(request.monitored_item_id)),
                    |entry| entry.key == MonitoredItemId::Server(request.monitored_item_id),
                )
                .map(|entry| &entry.item)
            {
                snapshots.push_with(|| {
                    Ok(ItemModificationSnapshot {
                        index,
                        id: request.monitored_item_id,
                        properties: item.properties.clone(),
                    })
                })?;
            }
        }
        Ok(())
    }

    /// Validate immutable identities and final handles, then publish one pre-admitted correlated batch.
    pub(super) fn commit_item_modifications(
        &mut self,
        id: u32,
        prepared: &mut [PreparedItemModification],
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        let subscription = self
            .subscriptions
            .find_mut(self.hashes.hash_one(id), |value| {
                value.subscription_id == id
            })
            .ok_or(StatusCode::BadSubscriptionIdInvalid)?;
        let scope = DecodeScope::new(subscription.client_handles.allocation_budget());
        let mut bindings = StagedVec::new(&scope, prepared.len())?;
        bindings.reserve(prepared.len())?;
        for modification in prepared.iter() {
            let key = MonitoredItemId::Server(modification.id);
            let item = &subscription
                .monitored_items
                .find(subscription.index_hashes.hash_one(key), |entry| {
                    entry.key == key
                })
                .ok_or(StatusCode::BadMonitoredItemIdInvalid)?
                .item;
            if !SharedDecoded::ptr_eq(&item.properties, &modification.expected) {
                return Err(Error::new(
                    StatusCode::BadInvalidState,
                    "Monitored item changed before revision publication",
                ));
            }
            if let Some(binding) = subscription.client_handles.find(
                subscription
                    .index_hashes
                    .hash_one(modification.client_handle),
                |value| value.handle == modification.client_handle,
            ) {
                match binding.key {
                    MonitoredItemId::Server(current) if current == modification.id => {}
                    MonitoredItemId::Server(current)
                        if prepared
                            .binary_search_by_key(&current, |value| value.id)
                            .is_ok_and(|index| {
                                prepared[index].client_handle != modification.client_handle
                            }) => {}
                    _ => {
                        return Err(Error::new(
                            StatusCode::BadUnexpectedError,
                            "Accepted client handle conflicts with a resident item",
                        ))
                    }
                }
            }
            bindings.push_with(|| {
                Ok(super::HandleBinding {
                    handle: modification.client_handle,
                    key,
                })
            })?;
        }
        let hashes = subscription.index_hashes.clone();
        let transaction = subscription.client_handles.prepare_upsert_staged(
            bindings,
            |value| hashes.hash_one(value.handle),
            |a, b| a.handle == b.handle,
        )?;
        subscription.observation = None;
        transaction.commit();
        // A renamed old key is removed only if no other accepted item claimed it in the new mapping.
        for modification in prepared {
            let key = MonitoredItemId::Server(modification.id);
            if let Some(entry) = subscription
                .monitored_items
                .find_mut(hashes.hash_one(key), |entry| entry.key == key)
            {
                let item = &mut entry.item;
                let old_handle = item.client_handle;
                item.client_handle = modification.client_handle;
                item.discard_oldest = modification.discard_oldest;
                item.sampling_interval = modification.sampling_interval;
                item.queue_size = modification.queue_size;
                std::mem::swap(&mut item.properties, &mut modification.replacement);
                if old_handle != item.client_handle {
                    subscription
                        .client_handles
                        .remove(hashes.hash_one(old_handle), |value| {
                            value.handle == old_handle && value.key == key
                        });
                }
            }
        }
        Ok(())
    }

    /// Preserve rejected items and transfer only accepted owners outside the cache mutex.
    pub(crate) fn delete_monitored_items(
        &mut self,
        id: u32,
        ids: &[u32],
        results: &[StatusCode],
        retired: &mut Vec<super::MonitoredItem>,
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        if ids.len() != results.len() || retired.capacity() - retired.len() < ids.len() {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Invalid item deletion result or retirement capacity",
            ));
        }
        let subscription = self
            .subscriptions
            .find_mut(self.hashes.hash_one(id), |subscription| {
                subscription.subscription_id == id
            })
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadSubscriptionIdInvalid,
                    "Subscription no longer exists",
                )
            })?;
        subscription.delete_monitored_items(ids, results, retired);
        Ok(())
    }

    pub(crate) fn set_triggering(
        &mut self,
        id: u32,
        item: u32,
        adds: &[u32],
        removes: &[u32],
        add_results: &[StatusCode],
        remove_results: &[StatusCode],
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        let subscription = self
            .subscriptions
            .find_mut(self.hashes.hash_one(id), |value| {
                value.subscription_id == id
            })
            .ok_or(StatusCode::BadSubscriptionIdInvalid)?;
        subscription.set_triggering(item, adds, removes, add_results, remove_results)
    }

    pub(crate) fn set_monitoring_mode(
        &mut self,
        subscription_id: u32,
        montiored_item_ids: &[u32],
        monitoring_mode: MonitoringMode,
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        if let Some(ref mut subscription) = self
            .subscriptions
            .find_mut(self.hashes.hash_one(subscription_id), |subscription| {
                subscription.subscription_id == subscription_id
            })
        {
            subscription.observation = None;
            for id in montiored_item_ids {
                if let Some(item) = subscription
                    .monitored_items
                    .find_mut(
                        subscription
                            .index_hashes
                            .hash_one(super::MonitoredItemId::Server(*id)),
                        |entry| entry.key == super::MonitoredItemId::Server(*id),
                    )
                    .map(|entry| &mut entry.item)
                {
                    item.set_monitoring_mode(monitoring_mode);
                }
            }
        }
        Ok(())
    }

    /// Prepare a complete admitted observation; callers release this cache before invoking user code.
    pub(crate) fn prepare_notification(
        &mut self,
        subscription_id: u32,
        notification: &NotificationMessage,
        available_sequence_numbers: &[u32],
    ) -> EncodingResult<Option<super::NotificationDispatch>> {
        let has_data = notification
            .notification_data
            .as_ref()
            .is_some_and(|data| !data.is_empty());
        let Some(sub) = self
            .subscriptions
            .find_mut(self.hashes.hash_one(subscription_id), |sub| {
                sub.subscription_id == subscription_id
            })
        else {
            if has_data {
                tracing::warn!(
                    subscription_id,
                    "Notification belongs to an unknown subscription"
                );
            }
            return Ok(None);
        };
        // Observation admission must succeed before delivery can create an ACK record.
        let observation = sub.observation(&self.allocation_budget)?;
        if has_data
            && !available_sequence_numbers.is_empty()
            && !self
                .acknowledgements
                .insert(subscription_id, notification.sequence_number)?
        {
            return Ok(None);
        }
        Ok(Some(super::NotificationDispatch {
            callback: sub.callback.clone(),
            observation,
        }))
    }

    pub(super) fn set_keep_alive_timeout(&mut self) {
        self.keep_alive_timeout = self
            .subscriptions
            .iter()
            .map(|v| {
                v.publishing_interval()
                    .checked_mul(v.max_keep_alive_count())
                    .unwrap_or(Duration::MAX)
            })
            .min()
    }

    pub(super) fn update_publish_limits(&mut self) {
        let publish_interval = self
            .subscriptions
            .iter()
            .filter(|s| s.publishing_enabled())
            .map(|s| s.publishing_interval().max(self.min_publish_interval))
            .min()
            .unwrap_or(Duration::ZERO);

        self.publication
            .subscriptions_changed(self.subscriptions.len(), publish_interval);
    }

    pub(super) fn clear_temporary_ids(
        &mut self,
        items: &[TempMonitoredItem],
        subscription_id: u32,
    ) {
        if let Some(subscription) = self
            .subscriptions
            .find_mut(self.hashes.hash_one(subscription_id), |subscription| {
                subscription.subscription_id == subscription_id
            })
        {
            for item in items {
                subscription.clear_temporary_id(item.temp_id);
            }
        }
    }

    pub(super) fn prepare_temporary_monitored_items(
        &mut self,
        items: &mut [TempMonitoredItem],
        subscription_id: u32,
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        // Preserve original request order while checking every handle before any publication.
        let subscription = self
            .subscriptions
            .find(self.hashes.hash_one(subscription_id), |subscription| {
                subscription.subscription_id == subscription_id
            })
            .ok_or(StatusCode::BadSubscriptionIdInvalid)?;
        if items.iter().enumerate().any(|(index, item)| {
            item.client_handle == 0
                || subscription
                    .client_handles
                    .find(
                        subscription.index_hashes.hash_one(item.client_handle),
                        |value| value.handle == item.client_handle,
                    )
                    .is_some()
                || items[..index]
                    .iter()
                    .any(|old| old.client_handle == item.client_handle)
        }) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Duplicate or conflicting temporary client handle",
            ));
        }
        for item in items.iter_mut() {
            let id = self.next_temp_id.ok_or(StatusCode::BadTooManyOperations)?;
            self.next_temp_id = id.checked_add(1);
            item.temp_id = id;
        }
        Ok(())
    }

    pub(super) fn insert_temporary_monitored_items(
        &mut self,
        items: &[TempMonitoredItem],
        subscription_id: u32,
    ) -> EncodingResult<()> {
        self.ensure_available()?;
        let subscription = self
            .subscriptions
            .find_mut(self.hashes.hash_one(subscription_id), |value| {
                value.subscription_id == subscription_id
            })
            .ok_or(StatusCode::BadSubscriptionIdInvalid)?;
        subscription.insert_temporary_monitored_items(items)
    }
}

#[cfg(test)]
#[path = "state_semantics_tests.rs"]
mod state_semantics_tests;
