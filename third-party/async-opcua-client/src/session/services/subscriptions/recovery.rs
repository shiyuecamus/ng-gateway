//! Complete desired subscriptions survive failed or cancelled native recovery.

use super::{
    revision::SubscriptionRevision, service::CreatedMonitoredItem, state::SubscriptionState,
    CreateMonitoredItem, CreateMonitoredItems, CreateSubscription, ItemProperties, Republish,
    SetTriggering, Subscription, TransferSubscriptions,
};
use crate::session_identity::SessionIdentity;
use crate::{callback::SubscriptionCallback, Session, UARequest};
use opcua_types::{
    admission::{
        buffer::StagedVec, cloning::AdmittedClone, shared::SharedDecoded, DecodeScope, Decoded,
    },
    EncodingResult, Error, MonitoredItemCreateRequest, MonitoringMode, MonitoringParameters,
    NotificationMessage, StatusCode, TimestampsToReturn,
};
use std::{
    hash::BuildHasher,
    time::{Duration, Instant},
};

/// A guarded desired item, independent of the old server's mutable allocation graph.
struct DesiredItem {
    previous_id: u32,
    client_handle: u32,
    properties: SharedDecoded<ItemProperties>,
    mode: MonitoringMode,
    interval: f64,
    queue: u32,
    discard_oldest: bool,
    triggers: Decoded<Vec<u32>>,
}

/// Immutable original desired state remains resident until the entire replacement batch is valid.
struct DesiredSubscription {
    previous_id: u32,
    interval: Duration,
    lifetime: u32,
    keepalive: u32,
    notifications: u32,
    priority: u8,
    enabled: bool,
    callback: SubscriptionCallback,
    items: StagedVec<DesiredItem>,
}

struct Replacement {
    previous_id: u32,
    subscription: Subscription,
}

struct Replayed {
    subscription_id: u32,
    message: Decoded<NotificationMessage>,
}

/// No asynchronous work is detached from cancellation. A failed attempt cannot be reactivated as ready.
struct Recovery<'a> {
    session: &'a Session,
    identity: SessionIdentity,
    deadline: Instant,
    complete: bool,
}

impl<'a> Recovery<'a> {
    fn begin(session: &'a Session) -> EncodingResult<Self> {
        let deadline = Instant::now()
            .checked_add(session.request_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        let identity = session
            .channel
            .server_session()
            .ok_or(StatusCode::BadSessionIdInvalid)?;
        let mut state = session.subscription_state.lock();
        state.ensure_available()?;
        state.recovering = true;
        Ok(Self {
            session,
            identity,
            deadline,
            complete: false,
        })
    }

    fn check(&self) -> EncodingResult<()> {
        self.session
            .channel
            .ensure_model_until(&self.identity, None, self.deadline)
            .map_err(Error::from)
    }
}

impl Drop for Recovery<'_> {
    fn drop(&mut self) {
        if !self.complete
            && self
                .session
                .channel
                .clear_session_if_current(&self.identity)
        {
            self.session.invalidate_requests();
        }
        self.session.subscription_state.lock().recovering = false;
    }
}

impl SubscriptionState {
    fn recovery_snapshot(&self) -> EncodingResult<StagedVec<DesiredSubscription>> {
        let scope = DecodeScope::new(&self.allocation_budget);
        let mut desired = StagedVec::new(&scope, self.subscriptions.len())?;
        desired.reserve(self.subscriptions.len())?;
        for subscription in self.subscriptions.iter() {
            desired.push_with(|| {
                let count = subscription
                    .monitored_items()
                    .filter(|item| item.id() != 0)
                    .count();
                let mut items = StagedVec::new(&scope, count)?;
                items.reserve(count)?;
                for item in subscription.monitored_items().filter(|item| item.id() != 0) {
                    items.push_with(|| {
                        let trigger_scope = DecodeScope::new(&self.allocation_budget);
                        let mut triggers =
                            trigger_scope.vector::<u32>(item.triggered_items().len())?;
                        triggers.extend(item.triggered_items().iter().copied());
                        Ok(DesiredItem {
                            previous_id: item.id(),
                            client_handle: item.client_handle(),
                            properties: item.properties.clone(),
                            mode: item.monitoring_mode,
                            interval: item.sampling_interval(),
                            queue: item.queue_size() as u32,
                            discard_oldest: item.discard_oldest(),
                            triggers: trigger_scope.finish(triggers),
                        })
                    })?;
                }
                Ok(DesiredSubscription {
                    previous_id: subscription.subscription_id(),
                    interval: subscription.publishing_interval(),
                    lifetime: subscription.lifetime_count(),
                    keepalive: subscription.max_keep_alive_count(),
                    notifications: subscription.max_notifications_per_publish(),
                    priority: subscription.priority(),
                    enabled: subscription.publishing_enabled(),
                    callback: subscription.callback.clone(),
                    items,
                })
            })?;
        }
        Ok(desired)
    }

    /// Every fallible preflight precedes removals. Caller-owned staging and retirement survive lock release.
    fn publish_recovered(
        &mut self,
        desired: &[DesiredSubscription],
        replacements: &mut Option<StagedVec<Replacement>>,
        retired: &mut Vec<Subscription>,
    ) -> EncodingResult<()> {
        if !self.recovering {
            return Err(Error::from(StatusCode::BadInvalidState));
        }
        let values = replacements.as_ref().ok_or(StatusCode::BadInternalError)?;
        if retired.capacity() - retired.len() < values.as_slice().len() {
            return Err(Error::from(StatusCode::BadEncodingLimitsExceeded));
        }
        for original in desired {
            let current = self
                .subscriptions
                .find(self.hashes.hash_one(original.previous_id), |value| {
                    value.subscription_id == original.previous_id
                })
                .ok_or(StatusCode::BadSubscriptionIdInvalid)?;
            if !current.callback.same_owner(&original.callback) {
                return Err(Error::new(
                    StatusCode::BadInvalidState,
                    "Desired callback changed during recovery",
                ));
            }
        }
        for (index, replacement) in values.as_slice().iter().enumerate() {
            if replacement.subscription.subscription_id == 0
                || values.as_slice()[..index].iter().any(|old| {
                    old.subscription.subscription_id == replacement.subscription.subscription_id
                })
                || self
                    .subscriptions
                    .find(
                        self.hashes
                            .hash_one(replacement.subscription.subscription_id),
                        |value| value.subscription_id == replacement.subscription.subscription_id,
                    )
                    .is_some_and(|current| {
                        !values
                            .as_slice()
                            .iter()
                            .any(|value| value.previous_id == current.subscription_id)
                    })
            {
                return Err(Error::new(
                    StatusCode::BadUnexpectedError,
                    "Recreated subscription IDs conflict",
                ));
            }
        }
        let hashes = self.hashes.clone();
        // Include all old rows in the actual old-plus-new table reservation before switching any key.
        self.subscriptions
            .reserve(values.as_slice().len(), |value| {
                hashes.hash_one(value.subscription_id)
            })?;
        for value in values.as_slice() {
            if let Some(old) = self
                .subscriptions
                .remove(hashes.hash_one(value.previous_id), |old| {
                    old.subscription_id == value.previous_id
                })
            {
                self.acknowledgements.remove_subscription(value.previous_id);
                retired.push(old);
            }
        }
        let values = replacements.take().ok_or(StatusCode::BadInternalError)?;
        for value in values {
            self.subscriptions.insert_with(
                hashes.hash_one(value.subscription.subscription_id),
                |value| hashes.hash_one(value.subscription_id),
                || Ok(value.subscription),
            )?;
        }
        self.set_keep_alive_timeout();
        self.update_publish_limits();
        Ok(())
    }
}

impl Session {
    /// Restore complete native desired state; callers must not report Connected on partial success.
    pub(crate) async fn transfer_subscriptions_from_old_session(&self) -> EncodingResult<()> {
        let mut attempt = Recovery::begin(self)?;
        let budget = self.encoding_context().read().allocation_budget().clone();
        let desired = self.subscription_state.lock().recovery_snapshot()?;
        if desired.as_slice().is_empty() {
            attempt.complete = true;
            return Ok(());
        }
        if self.recreate_monitored_items_chunk == 0 {
            return Err(Error::from(StatusCode::BadInvalidArgument));
        }
        let scope = DecodeScope::new(&budget);
        let mut ids = scope.vector::<u32>(desired.as_slice().len())?;
        ids.extend(desired.as_slice().iter().map(|value| value.previous_id));
        let ids = scope.finish(ids);
        attempt.check()?;
        let transfer = TransferSubscriptions::new(self)
            .subscription_ids({
                let scope = DecodeScope::new(&budget);
                let mut values = scope.vector::<u32>(ids.len())?;
                values.extend_from_slice(&ids);
                scope.finish(values)
            })
            .send_initial_values(true)
            .deadline(attempt.deadline)
            .send(&self.channel)
            .await;
        let transfer = match transfer {
            Ok(response) => Some(response),
            Err(error)
                if matches!(
                    error.status(),
                    StatusCode::BadServiceUnsupported | StatusCode::BadNotSupported
                ) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        attempt.check()?;
        let replay_keys = if let Some(response) = &transfer {
            let results = response.results.as_deref().unwrap_or(&[]);
            let mut state = self.subscription_state.lock();
            let unread = state
                .acknowledgements
                .transfer_replay_sequences(&ids, results)?;
            state.acknowledgements.transferred(&ids, results)?;
            unread
        } else {
            DecodeScope::new(&budget).finish(Vec::new())
        };
        let mut replacements =
            StagedVec::new(&DecodeScope::new(&budget), desired.as_slice().len())?;
        replacements.reserve(desired.as_slice().len())?;
        for (index, original) in desired.as_slice().iter().enumerate() {
            let status = transfer
                .as_ref()
                .map(|response| {
                    response
                        .results
                        .as_ref()
                        .ok_or(StatusCode::BadUnexpectedError)
                        .and_then(|results| {
                            results.get(index).ok_or(StatusCode::BadUnexpectedError)
                        })
                        .map(|value| value.status_code)
                })
                .transpose()?;
            if status.is_some_and(|status| status.is_good()) {
                continue;
            }
            if status.is_some_and(|status| {
                status != StatusCode::BadSubscriptionIdInvalid
                    && status != StatusCode::BadNotSupported
            }) {
                return Err(Error::new(
                    status.ok_or(StatusCode::BadInternalError)?,
                    "Subscription transfer refused restoration authority",
                ));
            }
            attempt.check()?;
            let response = CreateSubscription::new(self)
                .publishing_interval(original.interval)
                .max_lifetime_count(original.lifetime)
                .max_keep_alive_count(original.keepalive)
                .max_notifications_per_publish(original.notifications)
                .priority(original.priority)
                .publishing_enabled(original.enabled)
                .deadline(attempt.deadline)
                .send(&self.channel)
                .await?;
            let revision = SubscriptionRevision::try_from((
                response.revised_publishing_interval,
                response.revised_lifetime_count,
                response.revised_max_keep_alive_count,
            ))?;
            revision.ensure_schedulable(Instant::now())?;
            if response.subscription_id == 0 {
                return Err(Error::from(StatusCode::BadUnexpectedError));
            }
            let mut model = Subscription::new(
                response.subscription_id,
                revision.publishing_interval,
                revision.lifetime_count,
                revision.max_keep_alive_count,
                original.notifications,
                original.priority,
                original.enabled,
                original.callback.clone(),
            );
            let mapping_scope = DecodeScope::new(&budget);
            let mut mapping =
                mapping_scope.vector::<(u32, u32)>(original.items.as_slice().len())?;
            for chunk in original
                .items
                .as_slice()
                .chunks(self.recreate_monitored_items_chunk)
            {
                attempt.check()?;
                let request_scope = DecodeScope::new(&budget);
                let mut requests =
                    request_scope.vector::<MonitoredItemCreateRequest>(chunk.len())?;
                for item in chunk {
                    requests.push(MonitoredItemCreateRequest {
                        item_to_monitor: item
                            .properties
                            .item_to_monitor
                            .try_clone(&request_scope)?,
                        monitoring_mode: item.mode,
                        requested_parameters: MonitoringParameters {
                            client_handle: item.client_handle,
                            sampling_interval: item.interval,
                            queue_size: item.queue,
                            discard_oldest: item.discard_oldest,
                            filter: item.properties.requested_filter.try_clone(&request_scope)?,
                        },
                    });
                }
                let response = CreateMonitoredItems::new(model.subscription_id, self)
                    .items_to_create(request_scope.finish(requests))
                    .preserve_client_handles()
                    .timestamps_to_return(TimestampsToReturn::Both)
                    .deadline(attempt.deadline)
                    .send(&self.channel)
                    .await?;
                let mut created = StagedVec::new(&DecodeScope::new(&budget), chunk.len())?;
                created.reserve(chunk.len())?;
                for (original, result) in chunk.iter().zip(&response.results) {
                    validate_created(result)?;
                    mapping.push((original.previous_id, result.result.monitored_item_id));
                    created.push_with(|| {
                        Ok(CreateMonitoredItem {
                            id: result.result.monitored_item_id,
                            client_handle: original.client_handle,
                            monitoring_mode: original.mode,
                            queue_size: result.result.revised_queue_size,
                            discard_oldest: original.discard_oldest,
                            sampling_interval: result.result.revised_sampling_interval,
                            properties: ItemProperties::build(
                                &original.properties.item_to_monitor,
                                &original.properties.requested_filter,
                                &result.result.filter_result,
                                &budget,
                            )?,
                        })
                    })?;
                }
                model.insert_monitored_items(created)?;
            }
            mapping.sort_unstable_by_key(|entry| entry.0);
            let mapping = mapping_scope.finish(mapping);
            for item in original
                .items
                .as_slice()
                .iter()
                .filter(|item| !item.triggers.is_empty())
            {
                attempt.check()?;
                let trigger = map_item(&mapping, item.previous_id)?;
                let link_scope = DecodeScope::new(&budget);
                let mut links = link_scope.vector::<u32>(item.triggers.len())?;
                for previous in item.triggers.iter() {
                    links.push(map_item(&mapping, *previous)?);
                }
                let requested = link_scope.finish(links);
                let wire_scope = DecodeScope::new(&budget);
                let mut wire = wire_scope.vector::<u32>(requested.len())?;
                wire.extend_from_slice(&requested);
                let result = SetTriggering::new(model.subscription_id, trigger, self)
                    .links_to_add(wire_scope.finish(wire))
                    .deadline(attempt.deadline)
                    .send(&self.channel)
                    .await?;
                let statuses = result.add_results.as_deref().unwrap_or(&[]);
                if let Some(status) = statuses.iter().find(|status| !status.is_good()) {
                    return Err(Error::from(*status));
                }
                model.set_triggering(trigger, &requested, &[], statuses, &[])?;
            }
            replacements.push_with(|| {
                Ok(Replacement {
                    previous_id: original.previous_id,
                    subscription: model,
                })
            })?;
        }
        let mut replayed = StagedVec::new(&DecodeScope::new(&budget), replay_keys.len())?;
        replayed.reserve(replay_keys.len())?;
        for (subscription_id, sequence) in replay_keys.iter() {
            attempt.check()?;
            let response = Republish::new(*subscription_id, *sequence, self)
                .deadline(attempt.deadline)
                .send(&self.channel)
                .await?;
            replayed.push_with(|| {
                Ok(Replayed {
                    subscription_id: *subscription_id,
                    message: response.map(|value| value.notification_message),
                })
            })?;
        }
        let retired_scope = DecodeScope::new(&budget);
        let mut retired = retired_scope.vector::<Subscription>(replacements.as_slice().len())?;
        let mut replacements = Some(replacements);
        {
            // Generation and cache locks cover one bounded synchronous publication, never an await or application callback.
            let _authority = self
                .channel
                .subscription_authority(&attempt.identity, attempt.deadline)?;
            self.subscription_state.lock().publish_recovered(
                desired.as_slice(),
                &mut replacements,
                &mut retired,
            )?;
        }
        drop(retired_scope.finish(retired));
        for replay in replayed {
            attempt.check()?;
            let dispatch = {
                self.subscription_state.lock().prepare_notification(
                    replay.subscription_id,
                    &replay.message,
                    &[replay.message.sequence_number],
                )?
            };
            if let Some(dispatch) = dispatch {
                dispatch.dispatch(&replay.message);
            }
        }
        attempt.check()?;
        attempt.complete = true;
        self.trigger_publish_now();
        Ok(())
    }
}

fn map_item(mapping: &[(u32, u32)], previous: u32) -> EncodingResult<u32> {
    mapping
        .binary_search_by_key(&previous, |entry| entry.0)
        .map(|index| mapping[index].1)
        .map_err(|_| {
            Error::new(
                StatusCode::BadMonitoredItemIdInvalid,
                "A desired trigger target was not recreated",
            )
        })
}

fn validate_created(item: &CreatedMonitoredItem) -> EncodingResult<()> {
    if !item.result.status_code.is_good() {
        return Err(Error::from(item.result.status_code));
    }
    if item.result.monitored_item_id == 0
        || item.result.revised_queue_size == 0
        || !item.result.revised_sampling_interval.is_finite()
        || item.result.revised_sampling_interval < 0.0
    {
        return Err(Error::new(
            StatusCode::BadUnexpectedError,
            "Invalid recreated monitored-item revision",
        ));
    }
    Ok(())
}
