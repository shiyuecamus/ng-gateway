//! Explicit, admitted notification preparation and synchronous commit.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_nodes::events::event::Event;
use opcua_types::{
    admission::{buffer::StagedVec, shared::SharedDecoded, DecodeScope, Decoded},
    node_id::id_ref::IntoNodeIdRef,
    AttributeId, DataEncoding, DataValue, EncodingResult, Error, ObjectId, StatusCode,
};
use parking_lot::RwLockReadGuard;

use super::{MonitoredItemHandle, MonitoredItemKeyRef, SubscriptionCacheInner};

pub(super) enum Payload<'event> {
    Data(SharedDecoded<DataValue>),
    Event(&'event dyn Event),
}

pub(super) struct Delivery<'event> {
    ordinal: usize,
    pub handle: MonitoredItemHandle,
    pub payload: Payload<'event>,
}

/// Processing facts describe queue/filter acceptance, never wire delivery or client acknowledgement.
#[derive(Debug, Default, Clone, Copy)]
#[must_use]
pub struct NotificationOutcome {
    /// Present recipients whose filter or queue was evaluated.
    pub processed: usize,
    /// Recipients retaining a queued notification or deferred sample.
    pub queued_or_deferred: usize,
    /// Routing entries whose subscription or monitored item no longer exists.
    pub missing: usize,
    /// Present recipients that refused processing with a typed error.
    pub failed: usize,
    /// First processing failure, if any, in deterministic routing order.
    pub first_error: Option<StatusCode>,
}

impl NotificationOutcome {
    /// Require every present recipient to process its notification without a resource failure.
    pub fn ensure_success(self) -> EncodingResult<()> {
        match self.first_error {
            Some(status) => Err(Error::new(
                status,
                "One or more notification recipients failed",
            )),
            None => Ok(()),
        }
    }
    pub(super) fn merge(&mut self, other: Self) {
        self.processed += other.processed;
        self.queued_or_deferred += other.queued_or_deferred;
        self.missing += other.missing;
        self.failed += other.failed;
        if self.first_error.is_none() {
            self.first_error = other.first_error;
        }
    }
}

/// Preparation retains the actual routing slots and sample owners; dropping cancels the batch.
/// The cache read guard is synchronous and must not cross an await or a reentrant cache mutation.
#[must_use = "Call commit and inspect its outcome to apply prepared notifications"]
pub struct NotificationBatch<'cache, 'event> {
    lock: RwLockReadGuard<'cache, SubscriptionCacheInner>,
    entries: StagedVec<Delivery<'event>>,
    source_limit: usize,
    sources: usize,
}

impl<'cache, 'event> NotificationBatch<'cache, 'event> {
    pub(super) fn new(
        lock: RwLockReadGuard<'cache, SubscriptionCacheInner>,
        budget: &ByteBudget,
        source_limit: usize,
    ) -> EncodingResult<Self> {
        let recipients = lock
            .monitored_items
            .values()
            .try_fold(0usize, |count, entries| {
                count.checked_add(entries.len()).ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "Notification recipient count overflow",
                    )
                })
            })?;
        let limit = recipients.checked_mul(source_limit).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Notification batch count overflow",
            )
        })?;
        let entries = StagedVec::new(&DecodeScope::new(budget), limit)?;
        Ok(Self {
            lock,
            entries,
            source_limit,
            sources: 0,
        })
    }

    fn begin_source(&mut self) -> EncodingResult<()> {
        if self.sources == self.source_limit {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Notification source count exceeds its declared bound",
            ));
        }
        self.sources += 1;
        Ok(())
    }

    /// Prepare one complete admitted sample without cloning its payload for each recipient.
    pub fn data<'id>(
        &mut self,
        id: impl IntoNodeIdRef<'id>,
        attribute: AttributeId,
        value: Decoded<DataValue>,
    ) -> EncodingResult<()> {
        self.begin_source()?;
        if attribute == AttributeId::EventNotifier {
            return Ok(());
        }
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            value.allocation_budget(),
            self.entries.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Notification source belongs to another byte domain",
            ));
        }
        let Some(items) = self.lock.monitored_items.get(&MonitoredItemKeyRef {
            id: id.into_node_id_ref(),
            attribute_id: attribute,
        }) else {
            return Ok(());
        };
        let count = items.values().filter(|entry| entry.enabled).count();
        if count == 0 {
            return Ok(());
        }
        let required = self
            .entries
            .as_slice()
            .len()
            .checked_add(count)
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "Notification routing count overflow",
                )
            })?;
        self.entries
            .reserve(required)
            .map_err(|status| Error::new(status, "Notification routing admission refused"))?;
        let value = SharedDecoded::from(value);
        for (handle, entry) in items {
            if entry.enabled {
                let ordinal = self.entries.as_slice().len();
                self.entries.push_with(|| {
                    Ok(Delivery {
                        ordinal,
                        handle: *handle,
                        payload: Payload::Data(value.clone()),
                    })
                })?;
            }
        }
        Ok(())
    }

    /// Admit each routing slot before invoking a full-source sampler for its encoding.
    pub fn sample<'id>(
        &mut self,
        id: impl IntoNodeIdRef<'id>,
        attribute: AttributeId,
        sample: impl Fn(&DataEncoding) -> EncodingResult<Option<Decoded<DataValue>>>,
    ) -> EncodingResult<()> {
        self.begin_source()?;
        if attribute == AttributeId::EventNotifier {
            return Ok(());
        }
        let Some(items) = self.lock.monitored_items.get(&MonitoredItemKeyRef {
            id: id.into_node_id_ref(),
            attribute_id: attribute,
        }) else {
            return Ok(());
        };
        for (handle, entry) in items {
            if !entry.enabled {
                continue;
            }
            let required = self
                .entries
                .as_slice()
                .len()
                .checked_add(1)
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "Notification routing count overflow",
                    )
                })?;
            self.entries
                .reserve(required)
                .map_err(|status| Error::new(status, "Notification routing admission refused"))?;
            if let Some(value) = sample(&entry.data_encoding)? {
                if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                    value.allocation_budget(),
                    self.entries.allocation_budget(),
                ) {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                        "Sampled notification belongs to another byte domain",
                    ));
                }
                let value = SharedDecoded::from(value);
                let ordinal = self.entries.as_slice().len();
                self.entries.push_with(|| {
                    Ok(Delivery {
                        ordinal,
                        handle: *handle,
                        payload: Payload::Data(value),
                    })
                })?;
            }
        }
        Ok(())
    }

    /// Prepare an event for its source and the Server Object without copying its borrowed fields.
    pub fn event<'id>(
        &mut self,
        id: impl IntoNodeIdRef<'id>,
        event: &'event dyn Event,
    ) -> EncodingResult<()> {
        self.begin_source()?;
        let id = id.into_node_id_ref();
        let is_server = id == ObjectId::Server;
        let local = self.lock.monitored_items.get(&MonitoredItemKeyRef {
            id,
            attribute_id: AttributeId::EventNotifier,
        });
        let server = if is_server {
            None
        } else {
            self.lock.monitored_items.get(&MonitoredItemKeyRef {
                id: ObjectId::Server.into_node_id_ref(),
                attribute_id: AttributeId::EventNotifier,
            })
        };
        let count = local
            .into_iter()
            .chain(server)
            .flat_map(|items| items.values())
            .filter(|entry| entry.enabled)
            .count();
        let required = self
            .entries
            .as_slice()
            .len()
            .checked_add(count)
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "Event routing count overflow",
                )
            })?;
        self.entries
            .reserve(required)
            .map_err(|status| Error::new(status, "Event routing admission refused"))?;
        for items in local.into_iter().chain(server) {
            for (handle, entry) in items {
                if entry.enabled {
                    let ordinal = self.entries.as_slice().len();
                    self.entries.push_with(|| {
                        Ok(Delivery {
                            ordinal,
                            handle: *handle,
                            payload: Payload::Event(event),
                        })
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Commit every prepared recipient and return complete fixed-size processing facts.
    pub fn commit(mut self) -> EncodingResult<NotificationOutcome> {
        self.entries
            .as_mut()
            .sort_unstable_by_key(|entry| (entry.handle.subscription_id, entry.ordinal));
        let entries = self.entries.finish()?;
        let lock = self.lock;
        let outcome = entries.map(|entries| {
            let mut outcome = NotificationOutcome::default();
            let mut start = 0;
            while start < entries.len() {
                let subscription = entries[start].handle.subscription_id;
                let mut end = start + 1;
                while end < entries.len() && entries[end].handle.subscription_id == subscription {
                    end += 1;
                }
                let cache = lock
                    .subscription_to_session
                    .get(&subscription)
                    .and_then(|session| lock.session_subscriptions.get(session));
                match cache {
                    Some(cache) => outcome.merge(cache.lock().notify_batch(&entries[start..end])),
                    None => outcome.missing += end - start,
                }
                start = end;
            }
            outcome
        });
        Ok(*outcome)
    }
}
