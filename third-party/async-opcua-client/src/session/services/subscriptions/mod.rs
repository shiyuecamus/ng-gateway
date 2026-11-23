use crate::callback::SubscriptionCallback;
use opcua_nodes::allocation::table::AdmittedTable;
pub(crate) mod event_loop;
pub use event_loop::SubscriptionActivity;

mod acknowledgements;
mod callbacks;
mod event_loop_state;
mod recovery;
mod revision;
mod service;
pub(crate) mod state;

pub use callbacks::{
    DataChangeCallback, EventCallback, OnSubscriptionNotification, OnSubscriptionNotificationCore,
    SubscriptionCallbacks,
};

use std::{collections::hash_map::RandomState, hash::BuildHasher, time::Duration};

use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::admission::{
    buffer::StagedVec, cloning::AdmittedClone, shared::SharedDecoded, DecodeScope,
};
use opcua_types::extension_object::ExtensionObject;
use opcua_types::{EncodingResult, Error, StatusCode};
use opcua_types::{MonitoredItemCreateRequest, MonitoringMode, NotificationMessage, ReadValueId};

pub use service::{
    CreateMonitoredItems, CreateSubscription, DeleteMonitoredItems, DeleteSubscriptions,
    ModifyMonitoredItems, ModifySubscription, Publish, Republish, SetMonitoringMode,
    SetPublishingMode, SetTriggering, TransferSubscriptions,
};

pub use event_loop_state::{SubscriptionCache, SubscriptionEventLoopState};

use crate::session::services::subscriptions::{
    service::CreatedMonitoredItem, state::SubscriptionState,
};

/// The requested filter and its returned diagnostics have different protocol meanings.
#[derive(Debug)]
pub(crate) struct ItemProperties {
    item_to_monitor: ReadValueId,
    requested_filter: ExtensionObject,
    filter_result: ExtensionObject,
}
impl ItemProperties {
    /// Admit the shared block and every copied backing in the originating client domain.
    fn build(
        node: &ReadValueId,
        requested: &ExtensionObject,
        result: &ExtensionObject,
        budget: &ByteBudget,
    ) -> EncodingResult<SharedDecoded<Self>> {
        SharedDecoded::build(DecodeScope::new(budget), |scope| {
            Ok(Self {
                item_to_monitor: node.try_clone(scope)?,
                requested_filter: requested.try_clone(scope)?,
                filter_result: result.try_clone(scope)?,
            })
        })
    }
}

/// A captured immutable identity fences later replacement against deletion or another revision.
struct ItemModificationSnapshot {
    index: usize,
    id: u32,
    properties: SharedDecoded<ItemProperties>,
}

/// Complete replacement owners are prepared before acquiring the publication lock.
struct PreparedItemModification {
    id: u32,
    client_handle: u32,
    discard_oldest: bool,
    sampling_interval: f64,
    queue_size: usize,
    expected: SharedDecoded<ItemProperties>,
    replacement: SharedDecoded<ItemProperties>,
}

pub(crate) struct CreateMonitoredItem {
    pub id: u32,
    pub client_handle: u32,
    pub monitoring_mode: MonitoringMode,
    pub queue_size: u32,
    pub discard_oldest: bool,
    pub sampling_interval: f64,
    pub properties: SharedDecoded<ItemProperties>,
}

#[derive(Debug)]
/// Client-side representation of a monitored item.
pub struct MonitoredItem {
    /// This is the monitored item's id within the subscription
    id: u32,
    /// Notification handle, replaced only after a corresponding accepted modification.
    client_handle: u32,
    // Original-domain metadata remains intrinsic through every observer.
    properties: SharedDecoded<ItemProperties>,
    /// Queue size
    queue_size: usize,
    /// Monitoring mode
    monitoring_mode: MonitoringMode,
    /// Sampling interval
    sampling_interval: f64,
    /// Triggered items
    triggered_items: AdmittedTable<u32>,
    trigger_hashes: RandomState,
    /// Whether to discard oldest values on queue overflow
    discard_oldest: bool,
}

impl MonitoredItem {
    /// Server assigned ID of the monitored item.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Client assigned handle for the monitored item.
    pub fn client_handle(&self) -> u32 {
        self.client_handle
    }

    /// Attribute and node ID for the item the monitored item receives notifications for.
    pub fn item_to_monitor(&self) -> &ReadValueId {
        &self.properties.item_to_monitor
    }

    /// Sampling interval.
    pub fn sampling_interval(&self) -> f64 {
        self.sampling_interval
    }

    /// Queue size on the server.
    pub fn queue_size(&self) -> usize {
        self.queue_size
    }

    /// Whether the oldest values are discarded on queue overflow on the server.
    pub fn discard_oldest(&self) -> bool {
        self.discard_oldest
    }

    /// Original monitoring filter used for creation and recreation.
    pub fn requested_filter(&self) -> &ExtensionObject {
        &self.properties.requested_filter
    }

    /// Filter diagnostics returned by the last accepted creation or modification.
    pub fn filter_result(&self) -> &ExtensionObject {
        &self.properties.filter_result
    }

    pub(crate) fn set_monitoring_mode(&mut self, monitoring_mode: MonitoringMode) {
        self.monitoring_mode = monitoring_mode;
    }

    /// Reserve the exact unique new-set backing before applying accepted removals or additions.
    pub(crate) fn set_triggering(
        &mut self,
        adds: &[u32],
        removes: &[u32],
        add_results: &[StatusCode],
        remove_results: &[StatusCode],
    ) -> EncodingResult<()> {
        if adds.len() != add_results.len() || removes.len() != remove_results.len() {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Trigger result correspondence is incomplete",
            ));
        }
        let hashes = self.trigger_hashes.clone();
        let mut new_keys = AdmittedTable::<u32>::new(self.triggered_items.allocation_budget());
        for (id, status) in adds.iter().zip(add_results) {
            let hash = hashes.hash_one(*id);
            if status.is_good()
                && self
                    .triggered_items
                    .find(hash, |value| *value == *id)
                    .is_none()
                && new_keys.find(hash, |value| *value == *id).is_none()
            {
                new_keys.insert_with(hash, |value| hashes.hash_one(*value), || Ok(*id))?;
            }
        }
        self.triggered_items
            .reserve(new_keys.len(), |value| hashes.hash_one(*value))?;
        drop(new_keys);
        for (id, status) in removes.iter().zip(remove_results) {
            if status.is_good() {
                self.triggered_items
                    .remove(hashes.hash_one(*id), |value| *value == *id);
            }
        }
        for (id, status) in adds.iter().zip(add_results) {
            let hash = hashes.hash_one(*id);
            if status.is_good()
                && self
                    .triggered_items
                    .find(hash, |value| *value == *id)
                    .is_none()
            {
                self.triggered_items.insert_with(
                    hash,
                    |value| hashes.hash_one(*value),
                    || Ok(*id),
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn triggered_items(&self) -> &AdmittedTable<u32> {
        &self.triggered_items
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
enum MonitoredItemId {
    Temporary(u32),
    Server(u32),
}

/// Item rows retain their semantic key and intrinsic payload owner inside actual admitted buckets.
#[derive(Debug)]
struct ItemEntry {
    key: MonitoredItemId,
    item: MonitoredItem,
}

/// Copy-only secondary bindings carry no independent heap-shared identifier.
struct HandleBinding {
    handle: u32,
    key: MonitoredItemId,
}

/// Client-side representation of a subscription.
pub struct Subscription {
    /// Subscription id, supplied by server
    subscription_id: u32,
    /// Publishing interval in seconds
    publishing_interval: Duration,
    /// Lifetime count, revised by server
    lifetime_count: u32,
    /// Max keep alive count, revised by server
    max_keep_alive_count: u32,
    /// Max notifications per publish, revised by server
    max_notifications_per_publish: u32,
    /// Publishing enabled
    publishing_enabled: bool,
    /// Subscription priority
    priority: u8,

    /// A map of monitored items associated with the subscription (key = monitored_item_id)
    monitored_items: AdmittedTable<ItemEntry>,
    /// A map of client handle to monitored item id
    client_handles: AdmittedTable<HandleBinding>,
    index_hashes: RandomState,

    callback: SubscriptionCallback,
    observation: Option<SharedDecoded<ObservationIndex>>,
}

impl Subscription {
    /// Creates a new subscription using the supplied parameters and the supplied data change callback.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        subscription_id: u32,
        publishing_interval: Duration,
        lifetime_count: u32,
        max_keep_alive_count: u32,
        max_notifications_per_publish: u32,
        priority: u8,
        publishing_enabled: bool,
        status_change_callback: SubscriptionCallback,
    ) -> Subscription {
        Subscription {
            subscription_id,
            publishing_interval,
            lifetime_count,
            max_keep_alive_count,
            max_notifications_per_publish,
            publishing_enabled,
            priority,
            monitored_items: AdmittedTable::new(status_change_callback.allocation_budget()),
            client_handles: AdmittedTable::new(status_change_callback.allocation_budget()),
            index_hashes: RandomState::new(),
            callback: status_change_callback,
            observation: None,
        }
    }

    /// Get the monitored items in this subscription.
    pub fn monitored_items(&self) -> impl Iterator<Item = &MonitoredItem> {
        self.monitored_items.iter().map(|entry| &entry.item)
    }

    /// Get the subscription ID.
    pub fn subscription_id(&self) -> u32 {
        self.subscription_id
    }

    /// Get the configured publishing interval.
    pub fn publishing_interval(&self) -> Duration {
        self.publishing_interval
    }

    /// Get the `LifetimeCount` parameter for this subscription.
    pub fn lifetime_count(&self) -> u32 {
        self.lifetime_count
    }

    /// Get the configured priority.
    pub fn priority(&self) -> u8 {
        self.priority
    }

    /// Get the configured maximum keep alive count.
    pub fn max_keep_alive_count(&self) -> u32 {
        self.max_keep_alive_count
    }

    /// Get the configured maximum number of notifications per publish request.
    pub fn max_notifications_per_publish(&self) -> u32 {
        self.max_notifications_per_publish
    }

    /// Get whether publishing is enabled.
    pub fn publishing_enabled(&self) -> bool {
        self.publishing_enabled
    }

    pub(crate) fn set_publishing_interval(&mut self, publishing_interval: Duration) {
        self.publishing_interval = publishing_interval;
    }

    pub(crate) fn set_lifetime_count(&mut self, lifetime_count: u32) {
        self.lifetime_count = lifetime_count;
    }

    pub(crate) fn set_max_keep_alive_count(&mut self, max_keep_alive_count: u32) {
        self.max_keep_alive_count = max_keep_alive_count;
    }

    pub(crate) fn set_max_notifications_per_publish(&mut self, max_notifications_per_publish: u32) {
        self.max_notifications_per_publish = max_notifications_per_publish;
    }

    pub(crate) fn set_publishing_enabled(&mut self, publishing_enabled: bool) {
        self.publishing_enabled = publishing_enabled;
    }

    pub(crate) fn set_priority(&mut self, priority: u8) {
        self.priority = priority;
    }

    /// Prepare both actual resident indexes and all incoming row backing before publication.
    pub(crate) fn insert_monitored_items(
        &mut self,
        mut values: StagedVec<CreateMonitoredItem>,
    ) -> EncodingResult<()> {
        values.as_mut().sort_unstable_by_key(|item| item.id);
        if values
            .as_slice()
            .windows(2)
            .any(|items| items[0].id == items[1].id)
            || values.as_slice().iter().any(|item| {
                item.id == 0
                    || self
                        .monitored_items
                        .find(
                            self.index_hashes.hash_one(MonitoredItemId::Server(item.id)),
                            |entry| entry.key == MonitoredItemId::Server(item.id),
                        )
                        .is_some()
                    || self
                        .client_handles
                        .find(self.index_hashes.hash_one(item.client_handle), |binding| {
                            binding.handle == item.client_handle
                        })
                        .is_some_and(|binding| matches!(binding.key, MonitoredItemId::Server(_)))
            })
        {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Created item identities conflict",
            ));
        }
        let scope = DecodeScope::new(values.allocation_budget());
        let mut entries = StagedVec::new(&scope, values.as_slice().len())?;
        entries.reserve(values.as_slice().len())?;
        let mut bindings = StagedVec::new(&scope, values.as_slice().len())?;
        bindings.reserve(values.as_slice().len())?;
        for value in values {
            let key = MonitoredItemId::Server(value.id);
            bindings.push_with(|| {
                Ok(HandleBinding {
                    handle: value.client_handle,
                    key,
                })
            })?;
            entries.push_with(|| {
                let triggered_items = AdmittedTable::new(value.properties.allocation_budget());
                Ok(ItemEntry {
                    key,
                    item: MonitoredItem {
                        id: value.id,
                        client_handle: value.client_handle,
                        properties: value.properties,
                        queue_size: value.queue_size as usize,
                        monitoring_mode: value.monitoring_mode,
                        sampling_interval: value.sampling_interval,
                        triggered_items,
                        trigger_hashes: RandomState::new(),
                        discard_oldest: value.discard_oldest,
                    },
                })
            })?;
        }
        bindings.as_mut().sort_unstable_by_key(|value| value.handle);
        if bindings
            .as_slice()
            .windows(2)
            .any(|values| values[0].handle == values[1].handle)
        {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Created client handles conflict",
            ));
        }
        let hashes = self.index_hashes.clone();
        let item_tx = self.monitored_items.prepare_upsert_staged(
            entries,
            |entry| hashes.hash_one(entry.key),
            |a, b| a.key == b.key,
        )?;
        let binding_tx = self.client_handles.prepare_upsert_staged(
            bindings,
            |value| hashes.hash_one(value.handle),
            |a, b| a.handle == b.handle,
        )?;
        self.observation = None;
        item_tx.commit();
        binding_tx.commit();
        Ok(())
    }

    /// Move accepted owners to caller-owned admitted retirement without dropping payloads under the cache lock.
    pub(crate) fn delete_monitored_items(
        &mut self,
        ids: &[u32],
        results: &[StatusCode],
        retired: &mut Vec<MonitoredItem>,
    ) {
        self.observation = None;
        for (id, status) in ids.iter().zip(results) {
            if !status.is_good() {
                continue;
            }
            let key = MonitoredItemId::Server(*id);
            if let Some(entry) = self
                .monitored_items
                .remove(self.index_hashes.hash_one(key), |entry| entry.key == key)
            {
                let handle = entry.item.client_handle;
                self.client_handles
                    .remove(self.index_hashes.hash_one(handle), |binding| {
                        binding.handle == handle && binding.key == key
                    });
                retired.push(entry.item);
            }
        }
    }

    pub(crate) fn set_triggering(
        &mut self,
        id: u32,
        adds: &[u32],
        removes: &[u32],
        add_results: &[StatusCode],
        remove_results: &[StatusCode],
    ) -> EncodingResult<()> {
        self.observation = None;
        let key = MonitoredItemId::Server(id);
        let entry = self
            .monitored_items
            .find_mut(self.index_hashes.hash_one(key), |entry| entry.key == key)
            .ok_or(StatusCode::BadMonitoredItemIdInvalid)?;
        entry
            .item
            .set_triggering(adds, removes, add_results, remove_results)
    }

    fn clear_temporary_id(&mut self, id: u32) {
        self.observation = None;
        let key = MonitoredItemId::Temporary(id);
        if let Some(entry) = self
            .monitored_items
            .remove(self.index_hashes.hash_one(key), |entry| entry.key == key)
        {
            let handle = entry.item.client_handle;
            self.client_handles
                .remove(self.index_hashes.hash_one(handle), |binding| {
                    binding.handle == handle && binding.key == key
                });
        }
    }

    /// Both staged tables commit without a fallible allocation after any temporary row becomes visible.
    fn insert_temporary_monitored_items(
        &mut self,
        items: &[TempMonitoredItem],
    ) -> EncodingResult<()> {
        let scope = DecodeScope::new(self.monitored_items.allocation_budget());
        let mut entries = StagedVec::new(&scope, items.len())?;
        entries.reserve(items.len())?;
        let mut bindings = StagedVec::new(&scope, items.len())?;
        bindings.reserve(items.len())?;
        for value in items {
            let key = MonitoredItemId::Temporary(value.temp_id);
            bindings.push_with(|| {
                Ok(HandleBinding {
                    handle: value.client_handle,
                    key,
                })
            })?;
            entries.push_with(|| {
                Ok(ItemEntry {
                    key,
                    item: MonitoredItem {
                        id: 0,
                        client_handle: value.client_handle,
                        properties: value.properties.clone(),
                        queue_size: value.queue_size as usize,
                        monitoring_mode: value.monitoring_mode,
                        sampling_interval: value.sampling_interval,
                        triggered_items: AdmittedTable::new(value.properties.allocation_budget()),
                        trigger_hashes: RandomState::new(),
                        discard_oldest: value.discard_oldest,
                    },
                })
            })?;
        }
        let hashes = self.index_hashes.clone();
        let item_tx = self.monitored_items.prepare_upsert_staged(
            entries,
            |entry| hashes.hash_one(entry.key),
            |a, b| a.key == b.key,
        )?;
        let binding_tx = self.client_handles.prepare_upsert_staged(
            bindings,
            |value| hashes.hash_one(value.handle),
            |a, b| a.handle == b.handle,
        )?;
        self.observation = None;
        item_tx.commit();
        binding_tx.commit();
        Ok(())
    }
}

/// An immutable complete subscription observation retained throughout application dispatch.
pub struct MonitoredItemMap<'a> {
    items: &'a AdmittedTable<MonitoredItem>,
    hashes: &'a RandomState,
}
impl<'a> MonitoredItemMap<'a> {
    /// Resolve the original client handle in this publication's full immutable metadata version.
    pub fn get(&self, client_handle: u32) -> Option<&'a MonitoredItem> {
        self.items
            .find(self.hashes.hash_one(client_handle), |item| {
                item.client_handle == client_handle
            })
    }
}

/// One immutable full subscription view is rebuilt only after configuration changes.
struct ObservationIndex {
    items: AdmittedTable<MonitoredItem>,
    hashes: RandomState,
}

/// Stack dispatch retains callback and original admitted observation without holding the mutable cache.
pub(crate) struct NotificationDispatch {
    callback: SubscriptionCallback,
    observation: SharedDecoded<ObservationIndex>,
}

impl NotificationDispatch {
    pub(crate) fn dispatch(self, notification: &NotificationMessage) {
        self.callback.dispatch(
            notification,
            MonitoredItemMap {
                items: &self.observation.items,
                hashes: &self.observation.hashes,
            },
        );
    }
}

impl MonitoredItem {
    /// Copy scalar state and guarded properties, admitting any copied trigger backing before allocation.
    fn observation(&self, budget: &ByteBudget) -> EncodingResult<Self> {
        if !self.properties.is_admitted_by(budget) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Observed item belongs to another original domain",
            ));
        }
        let hashes = self.trigger_hashes.clone();
        let mut triggered_items = AdmittedTable::new(budget);
        triggered_items.reserve(self.triggered_items.len(), |value| hashes.hash_one(*value))?;
        for value in self.triggered_items.iter() {
            triggered_items.insert_with(
                hashes.hash_one(*value),
                |value| hashes.hash_one(*value),
                || Ok(*value),
            )?;
        }
        Ok(Self {
            id: self.id,
            client_handle: self.client_handle,
            properties: self.properties.clone(),
            queue_size: self.queue_size,
            monitoring_mode: self.monitoring_mode,
            sampling_interval: self.sampling_interval,
            triggered_items,
            trigger_hashes: hashes,
            discard_oldest: self.discard_oldest,
        })
    }
}

impl Subscription {
    /// Full immutable index preserves the callback lookup contract; steady-state delivery clones only guards.
    fn observation(
        &mut self,
        budget: &ByteBudget,
    ) -> EncodingResult<SharedDecoded<ObservationIndex>> {
        if let Some(observation) = &self.observation {
            return Ok(observation.clone());
        }
        let hashes = RandomState::new();
        let observation = SharedDecoded::build(DecodeScope::new(budget), |_| {
            let mut items = AdmittedTable::new(budget);
            items.reserve(self.monitored_items.len(), |item: &MonitoredItem| {
                hashes.hash_one(item.client_handle)
            })?;
            for item in self.monitored_items.iter().map(|entry| &entry.item) {
                let handle = item.client_handle;
                if items
                    .find(hashes.hash_one(handle), |item| item.client_handle == handle)
                    .is_some()
                {
                    return Err(Error::new(
                        StatusCode::BadInvalidState,
                        "Observed client handle is ambiguous",
                    ));
                }
                items.insert_with(
                    hashes.hash_one(handle),
                    |item| hashes.hash_one(item.client_handle),
                    || item.observation(budget),
                )?;
            }
            Ok(ObservationIndex { items, hashes })
        })?;
        self.observation = Some(observation.clone());
        Ok(observation)
    }
}

#[derive(Debug, Clone, Copy)]
/// Limits for publish requests, calculated based on the number of subscriptions
/// and the expected publish interval and message roundtrip time.
pub struct PublishLimits {
    /// Absolute local limit on Publish futures owned by this session.
    max_pending_requests: std::num::NonZeroUsize,
    message_roundtrip: Duration,
    publish_interval: Duration,
    subscriptions: usize,
    min_publish_requests: usize,
    max_publish_requests: usize,
}

#[cfg(test)]
#[path = "publish_limits_tests.rs"]
mod publish_admission_limits_tests;

impl PublishLimits {
    /// Default finite Publish pipeline, shared with gateway configuration adapters.
    pub const DEFAULT_MAX_PENDING_REQUESTS: std::num::NonZeroUsize =
        std::num::NonZeroUsize::MIN.saturating_add(15);
    const MIN_MESSAGE_ROUNDTRIP: Duration = Duration::from_millis(10);
    const REQUESTS_PER_SUBSCRIPTION: usize = 2;

    pub(crate) fn new(max_pending_requests: std::num::NonZeroUsize) -> Self {
        Self {
            max_pending_requests,
            message_roundtrip: Self::MIN_MESSAGE_ROUNDTRIP,
            publish_interval: Duration::ZERO,
            subscriptions: 0,
            min_publish_requests: 0,
            max_publish_requests: 0,
        }
    }

    pub(crate) fn update_message_roundtrip(&mut self, message_roundtrip: Duration) {
        self.message_roundtrip = message_roundtrip.max(Self::MIN_MESSAGE_ROUNDTRIP);
        self.calculate_publish_limits();
    }

    pub(crate) fn update_subscriptions(
        &mut self,
        subscriptions: usize,
        publish_interval: Duration,
    ) {
        self.subscriptions = subscriptions;
        self.publish_interval = publish_interval;
        self.calculate_publish_limits();
    }

    fn calculate_publish_limits(&mut self) {
        let ceiling = self.max_pending_requests.get();
        // This clips concurrency demand, never subscription or notification coverage.
        self.min_publish_requests = self
            .subscriptions
            .saturating_mul(Self::REQUESTS_PER_SUBSCRIPTION)
            .min(ceiling);
        if self.subscriptions == 0 || self.publish_interval.is_zero() {
            // With no enabled publishing interval, retain only the finite keep-alive demand.
            self.max_publish_requests = self.min_publish_requests;
        } else {
            let waves = self
                .message_roundtrip
                .as_nanos()
                .div_ceil(self.publish_interval.as_nanos())
                .min(ceiling as u128) as usize;
            self.max_publish_requests =
                self.min_publish_requests.saturating_mul(waves).min(ceiling);
        }
    }
}

struct TempMonitoredItem {
    temp_id: u32,
    client_handle: u32,
    properties: SharedDecoded<ItemProperties>,
    queue_size: u32,
    monitoring_mode: MonitoringMode,
    sampling_interval: f64,
    discard_oldest: bool,
}

/// Original-domain temporary owners cover notifications arriving before the creation response.
/// Cancellation removes only this attempt's temporary identities; final handles remain intact.
pub struct PreInsertMonitoredItems<'a> {
    items: StagedVec<TempMonitoredItem>,
    registered: bool,
    subscription_id: u32,
    lock: &'a opcua_core::sync::Mutex<SubscriptionState>,
}
impl<'a> PreInsertMonitoredItems<'a> {
    /// Prepare every metadata owner before publishing any temporary item.
    pub fn new(
        lock: &'a opcua_core::sync::Mutex<SubscriptionState>,
        subscription_id: u32,
        items: &[MonitoredItemCreateRequest],
        budget: &ByteBudget,
    ) -> EncodingResult<Self> {
        let scope = DecodeScope::new(budget);
        let mut pending = StagedVec::new(&scope, items.len())?;
        pending.reserve(items.len())?;
        for item in items {
            pending.push_with(|| {
                Ok(TempMonitoredItem {
                    temp_id: 0,
                    client_handle: item.requested_parameters.client_handle,
                    properties: ItemProperties::build(
                        &item.item_to_monitor,
                        &item.requested_parameters.filter,
                        &ExtensionObject::null(),
                        budget,
                    )?,
                    queue_size: item.requested_parameters.queue_size,
                    monitoring_mode: item.monitoring_mode,
                    sampling_interval: item.requested_parameters.sampling_interval,
                    discard_oldest: item.requested_parameters.discard_oldest,
                })
            })?;
        }
        let mut owner = Self {
            items: pending,
            registered: false,
            subscription_id,
            lock,
        };
        let mut state = lock.lock();
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            &state.allocation_budget,
            budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Temporary items belong to another client domain",
            ));
        }
        // No publication occurs until every ID, handle and both map capacities have been checked.
        state.prepare_temporary_monitored_items(owner.items.as_mut(), subscription_id)?;
        state.insert_temporary_monitored_items(owner.items.as_slice(), subscription_id)?;
        owner.registered = true;
        drop(state);
        Ok(owner)
    }

    /// Prepare distinct filter diagnostics and all replacement metadata before final publication.
    pub fn finish(self, results: &[CreatedMonitoredItem]) -> EncodingResult<()> {
        if results.len() != self.items.as_slice().len() {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Incomplete created-item correspondence",
            ));
        }
        let budget = self.items.allocation_budget();
        let scope = DecodeScope::new(budget);
        let mut created = StagedVec::new(&scope, results.len())?;
        created.reserve(results.len())?;
        for (pending, item) in self.items.as_slice().iter().zip(results) {
            if !item.result.status_code.is_good() {
                continue;
            }
            if item.result.monitored_item_id == 0
                || item.result.revised_queue_size == 0
                || !item.result.revised_sampling_interval.is_finite()
                || item.result.revised_sampling_interval < 0.0
                || item.requested_parameters.client_handle != pending.client_handle
            {
                return Err(Error::new(
                    StatusCode::BadUnexpectedError,
                    "Invalid created-item revision",
                ));
            }
            created.push_with(|| {
                Ok(CreateMonitoredItem {
                    id: item.result.monitored_item_id,
                    client_handle: pending.client_handle,
                    discard_oldest: pending.discard_oldest,
                    monitoring_mode: pending.monitoring_mode,
                    queue_size: item.result.revised_queue_size,
                    sampling_interval: item.result.revised_sampling_interval,
                    properties: ItemProperties::build(
                        &pending.properties.item_to_monitor,
                        &pending.properties.requested_filter,
                        &item.result.filter_result,
                        budget,
                    )?,
                })
            })?;
        }
        // The temporary owner retains each replaced property until after this lock is released.
        let result = self.lock.lock().insert_monitored_items(
            self.subscription_id,
            self.items.as_slice(),
            created,
        );
        result
    }
}
impl Drop for PreInsertMonitoredItems<'_> {
    fn drop(&mut self) {
        if self.registered {
            self.lock
                .lock()
                .clear_temporary_ids(self.items.as_slice(), self.subscription_id);
        }
    }
}
