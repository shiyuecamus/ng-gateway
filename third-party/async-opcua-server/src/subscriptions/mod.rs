use opcua_nodes::events::event::Event;
mod monitored_item;
pub mod notify;
mod session_subscriptions;
mod subscription;

use std::{hash::Hash, sync::Arc, time::Instant};

use chrono::Utc;
use hashbrown::{hash_map::Entry, Equivalent, HashMap};
pub use monitored_item::{CreateMonitoredItem, MonitoredItem};
use notify::{NotificationBatch, NotificationOutcome};
use opcua_core::{trace_read_lock, trace_write_lock};
use opcua_nodes::TypeTree;
use opcua_types::admission::{shared::SharedDecoded, DecodeScope};
pub use session_subscriptions::SessionSubscriptions;
use subscription::TickReason;
pub use subscription::{MonitoredItemHandle, Subscription, SubscriptionState};
use tracing::error;

use opcua_core::sync::{Mutex, RwLock};

use opcua_types::{
    node_id::id_ref::{IdentifierRef, NodeIdRef},
    AttributeId, CreateSubscriptionRequest, CreateSubscriptionResponse, DataEncoding, DataValue,
    DateTimeUtc, MessageSecurityMode, ModifySubscriptionRequest, ModifySubscriptionResponse,
    MonitoredItemCreateResult, MonitoredItemModifyRequest, MonitoringMode, NodeId,
    NotificationMessage, PublishRequest, RepublishRequest, RepublishResponse, ResponseHeader,
    SetPublishingModeRequest, SetPublishingModeResponse, StatusCode, TimestampsToReturn,
    TransferResult, TransferSubscriptionsRequest, TransferSubscriptionsResponse,
};

use super::{
    authenticator::UserToken,
    info::ServerInfo,
    node_manager::{MonitoredItemRef, MonitoredItemUpdateRef, RequestContext, ServerContext},
    session::instance::Session,
    SubscriptionLimits,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MonitoredItemKey {
    id: NodeId,
    attribute_id: AttributeId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MonitoredItemKeyRef<T: IdentifierRef> {
    id: NodeIdRef<T>,
    attribute_id: AttributeId,
}

impl<T> Hash for MonitoredItemKeyRef<T>
where
    T: IdentifierRef,
{
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
        self.attribute_id.hash(state);
    }
}

impl<T: IdentifierRef> Equivalent<MonitoredItemKey> for MonitoredItemKeyRef<T> {
    fn equivalent(&self, key: &MonitoredItemKey) -> bool {
        self.id == key.id && self.attribute_id == key.attribute_id
    }
}

/// A basic description of the monitoring parameters for a monitored item, used
/// for conditional sampling.
pub struct MonitoredItemEntry {
    /// Whether the monitored item is currently active.
    pub enabled: bool,
    /// The data encoding of the monitored item.
    pub data_encoding: DataEncoding,
}

struct SubscriptionCacheInner {
    /// Map from session ID to subscription cache
    session_subscriptions: HashMap<u32, SharedDecoded<Mutex<SessionSubscriptions>>>,
    /// Map from subscription ID to session ID.
    subscription_to_session: HashMap<u32, u32>,
    /// Map from notifier node ID to monitored item handles.
    monitored_items: HashMap<MonitoredItemKey, HashMap<MonitoredItemHandle, MonitoredItemEntry>>,
}

/// Structure storing all subscriptions and monitored items on the server.
/// Used to notify users of changes.
///
/// Subscriptions can outlive sessions, and sessions can outlive connections,
/// so neither can be owned by the connection. This provides convenient methods for
/// manipulating subscriptions.
pub struct SubscriptionCache {
    /// Server lifetime authority shared by every periodic producer using this cache.
    pub(crate) stop_token: tokio_util::sync::CancellationToken,
    inner: RwLock<SubscriptionCacheInner>,
    /// Configured limits on subscriptions.
    limits: SubscriptionLimits,
    budget: ng_gateway_runtime::admission::ByteBudget,
}

impl SubscriptionCache {
    /// Original aggregate authority required by producers joining this publication domain.
    pub(crate) fn allocation_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
        &self.budget
    }

    pub(crate) fn new(
        limits: SubscriptionLimits,
        budget: &ng_gateway_runtime::admission::ByteBudget,
        stop_token: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            stop_token,
            inner: RwLock::new(SubscriptionCacheInner {
                session_subscriptions: HashMap::new(),
                subscription_to_session: HashMap::new(),
                monitored_items: HashMap::new(),
            }),
            limits,
            budget: budget.clone(),
        }
    }

    /// Get the `SessionSubscriptions` object for a single session by its numeric ID.
    pub fn get_session_subscriptions(
        &self,
        session_id: u32,
    ) -> Option<SharedDecoded<Mutex<SessionSubscriptions>>> {
        let inner = trace_read_lock!(self.inner);
        inner.session_subscriptions.get(&session_id).cloned()
    }

    /// This is the periodic subscription tick where we check for
    /// triggered subscriptions.
    ///
    pub(crate) async fn periodic_tick(&self, context: &ServerContext) {
        // TODO: Look into replacing this with a smarter system, in theory it should be possible to
        // always just sleep for the exact time until the next expired publish request, which could
        // be more efficient, and would be more responsive.
        let mut to_delete = Vec::new();
        let mut items_to_delete = Vec::new();
        {
            let now = Utc::now();
            let now_instant = Instant::now();
            let lck = trace_read_lock!(self.inner);
            for (session_id, sub) in lck.session_subscriptions.iter() {
                let mut sub_lck = sub.lock();
                items_to_delete.push((
                    sub_lck.session().clone(),
                    sub_lck.tick(&now, now_instant, TickReason::TickTimerFired),
                ));
                if sub_lck.is_ready_to_delete() {
                    to_delete.push(*session_id);
                }
            }
        }
        if !to_delete.is_empty() {
            let mut lck = trace_write_lock!(self.inner);
            for id in to_delete {
                lck.session_subscriptions.remove(&id);
            }
            context
                .info
                .diagnostics
                .set_current_subscription_count(lck.subscription_to_session.len() as u32);
        }
        if !items_to_delete.is_empty() {
            Self::delete_expired_monitored_items(context, items_to_delete).await;
        }
    }

    async fn delete_expired_monitored_items(
        context: &ServerContext,
        items_to_delete: Vec<(Arc<RwLock<Session>>, Vec<MonitoredItemRef>)>,
    ) {
        for (session, items) in items_to_delete {
            // Create a local request context, since we need to call delete monitored items.

            let (id, token, namespaces) = {
                let lck = session.read();
                let Some(token) = lck.user_token() else {
                    error!("Active session missing user token, this should be impossible");
                    continue;
                };

                (
                    lck.session_id_numeric(),
                    token.clone(),
                    lck.namespaces.clone(),
                )
            };
            let ctx = RequestContext {
                current_node_manager_index: 0,
                namespaces,
                operation_received_at: None,
                operation_deadline: None,
                session,
                session_id: id,
                authenticator: context.authenticator.clone(),
                token,
                type_tree: context.type_tree.clone(),
                subscriptions: context.subscriptions.clone(),
                info: context.info.clone(),
                type_tree_getter: context.type_tree_getter.clone(),
            };

            for mgr in context.node_managers.iter() {
                let owned: Vec<_> = items
                    .iter()
                    .filter(|n| mgr.owns_node(n.node_id()))
                    .collect();

                if owned.is_empty() {
                    continue;
                }

                mgr.delete_monitored_items(&ctx, &owned).await;
            }
        }
    }

    pub(crate) fn create_subscription(
        &self,
        session_id: u32,
        request: &CreateSubscriptionRequest,
        context: &RequestContext,
    ) -> Result<CreateSubscriptionResponse, StatusCode> {
        let key = self
            .session_key(&context.session)
            .map_err(StatusCode::from)?;
        let mut lck = trace_write_lock!(self.inner);
        if !lck.session_subscriptions.contains_key(&session_id) {
            lck.session_subscriptions
                .try_reserve(1)
                .map_err(|_| StatusCode::BadOutOfMemory)?;
        }
        let cache = match lck.session_subscriptions.entry(session_id) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => {
                let prepared = SharedDecoded::build(DecodeScope::new(&self.budget), |_| {
                    Ok(Mutex::new(SessionSubscriptions::new(
                        self.limits,
                        key,
                        Arc::clone(&context.session),
                        context.info.type_tree_getter.get_type_tree_static(context),
                        &self.budget,
                    )?))
                })
                .map_err(StatusCode::from)?;
                entry.insert(prepared).clone()
            }
        };
        let mut cache_lck = cache.lock();
        let res = cache_lck.create_subscription(request, &context.info)?;
        lck.subscription_to_session
            .insert(res.subscription_id, session_id);
        context
            .info
            .diagnostics
            .set_current_subscription_count(lck.subscription_to_session.len() as u32);
        context.info.diagnostics.inc_subscription_count();
        Ok(res)
    }

    pub(crate) fn modify_subscription(
        &self,
        session_id: u32,
        request: &ModifySubscriptionRequest,
        info: &ServerInfo,
    ) -> Result<ModifySubscriptionResponse, StatusCode> {
        let Some(cache) = ({
            let lck = trace_read_lock!(self.inner);
            lck.session_subscriptions.get(&session_id).cloned()
        }) else {
            return Err(StatusCode::BadNoSubscription);
        };
        let mut cache_lck = cache.lock();
        cache_lck.modify_subscription(request, info)
    }

    pub(crate) fn set_publishing_mode(
        &self,
        session_id: u32,
        request: &SetPublishingModeRequest,
    ) -> Result<SetPublishingModeResponse, StatusCode> {
        let Some(cache) = ({
            let lck = trace_read_lock!(self.inner);
            lck.session_subscriptions.get(&session_id).cloned()
        }) else {
            return Err(StatusCode::BadNoSubscription);
        };
        let mut cache_lck = cache.lock();
        cache_lck.set_publishing_mode(request)
    }

    pub(crate) fn republish(
        &self,
        session_id: u32,
        request: &RepublishRequest,
    ) -> Result<opcua_types::admission::Decoded<RepublishResponse>, StatusCode> {
        let Some(cache) = ({
            let lck = trace_read_lock!(self.inner);
            lck.session_subscriptions.get(&session_id).cloned()
        }) else {
            return Err(StatusCode::BadNoSubscription);
        };
        let cache_lck = cache.lock();
        cache_lck.republish(request)
    }

    pub(crate) fn enqueue_publish_request(
        &self,
        session_id: u32,
        now: &DateTimeUtc,
        now_instant: Instant,
        request: PendingPublish,
    ) -> Result<(), StatusCode> {
        let Some(cache) = ({
            let lck = trace_read_lock!(self.inner);
            lck.session_subscriptions.get(&session_id).cloned()
        }) else {
            return Err(StatusCode::BadNoSubscription);
        };

        let mut cache_lck = cache.lock();
        cache_lck.enqueue_publish_request(now, now_instant, request);
        Ok(())
    }

    /// Prepare a bounded synchronous batch; commit is explicit and dropping cancels preparation.
    pub fn notification_batch<'cache, 'event>(
        &'cache self,
        source_limit: usize,
    ) -> opcua_types::EncodingResult<NotificationBatch<'cache, 'event>> {
        NotificationBatch::new(trace_read_lock!(self.inner), &self.budget, source_limit)
    }

    /// Process a finite full-source data batch and return queue/filter acceptance facts.
    pub fn notify_data_change<'id>(
        &self,
        items: impl Iterator<
            Item = (
                opcua_types::admission::Decoded<DataValue>,
                &'id NodeId,
                AttributeId,
            ),
        >,
    ) -> opcua_types::EncodingResult<NotificationOutcome> {
        let limit = items.size_hint().1.ok_or_else(|| {
            opcua_types::Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Notification batch needs a finite source bound",
            )
        })?;
        let mut batch = self.notification_batch(limit)?;
        for (value, id, attribute) in items {
            batch.data(id, attribute, value)?;
        }
        batch.commit()
    }

    /// Sample complete source values; each item's range is selected once at its own boundary.
    pub fn maybe_notify_source<'id>(
        &self,
        items: impl Iterator<Item = (&'id NodeId, AttributeId)>,
        sample: impl Fn(
            &NodeId,
            AttributeId,
            &DataEncoding,
        ) -> opcua_types::EncodingResult<
            Option<opcua_types::admission::Decoded<DataValue>>,
        >,
    ) -> Result<(), StatusCode> {
        let limit = items
            .size_hint()
            .1
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let mut batch = self.notification_batch(limit).map_err(StatusCode::from)?;
        for (id, attribute) in items {
            batch
                .sample(id, attribute, |encoding| sample(id, attribute, encoding))
                .map_err(StatusCode::from)?;
        }
        batch
            .commit()
            .and_then(NotificationOutcome::ensure_success)
            .map_err(StatusCode::from)
    }

    /// Process borrowed events synchronously; no borrowed event is retained after commit.
    pub fn notify_events<'event>(
        &self,
        items: impl Iterator<Item = (&'event dyn Event, &'event NodeId)>,
    ) -> opcua_types::EncodingResult<NotificationOutcome> {
        let limit = items.size_hint().1.ok_or_else(|| {
            opcua_types::Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Event batch needs a finite source bound",
            )
        })?;
        let mut batch = self.notification_batch(limit)?;
        for (event, id) in items {
            batch.event(id, event)?;
        }
        batch.commit()
    }

    pub(crate) fn create_monitored_items(
        &self,
        session_id: u32,
        subscription_id: u32,
        requests: &[CreateMonitoredItem],
    ) -> Result<opcua_types::admission::Decoded<Vec<MonitoredItemCreateResult>>, StatusCode> {
        let mut lck = trace_write_lock!(self.inner);
        let Some(cache) = lck.session_subscriptions.get(&session_id).cloned() else {
            return Err(StatusCode::BadNoSubscription);
        };

        let mut cache_lck = cache.lock();
        let result = cache_lck.create_monitored_items(subscription_id, requests);
        if let Ok(res) = &result {
            for (create, res) in requests.iter().zip(res.iter()) {
                if res.status_code.is_good() {
                    let key = MonitoredItemKey {
                        id: create.item_to_monitor().node_id.clone(),
                        attribute_id: create.item_to_monitor().attribute_id,
                    };

                    lck.monitored_items.entry(key).or_default().insert(
                        create.handle(),
                        MonitoredItemEntry {
                            enabled: !matches!(create.monitoring_mode(), MonitoringMode::Disabled),
                            data_encoding: create.item_to_monitor().data_encoding.clone(),
                        },
                    );
                }
            }
        }

        result
    }

    pub(crate) fn modify_monitored_items(
        &self,
        session_id: u32,
        subscription_id: u32,
        info: &ServerInfo,
        timestamps_to_return: TimestampsToReturn,
        requests: Vec<MonitoredItemModifyRequest>,
        type_tree: &dyn TypeTree,
    ) -> Result<Vec<MonitoredItemUpdateRef>, StatusCode> {
        let Some(cache) = ({
            let lck = trace_read_lock!(self.inner);
            lck.session_subscriptions.get(&session_id).cloned()
        }) else {
            return Err(StatusCode::BadNoSubscription);
        };

        let mut cache_lck = cache.lock();
        cache_lck.modify_monitored_items(
            subscription_id,
            info,
            timestamps_to_return,
            requests,
            type_tree,
        )
    }

    /// Snapshot a current active session before allocating or publishing subscription ownership.
    fn session_key(
        &self,
        session: &RwLock<Session>,
    ) -> opcua_types::EncodingResult<SharedDecoded<PersistentSessionKey>> {
        let session = trace_read_lock!(session);
        let token = session.validate_activated().map_err(|status| {
            opcua_types::Error::new(
                status,
                "Subscription identity requires a current active session",
            )
        })?;
        PersistentSessionKey::new(
            token,
            session.message_security_mode(),
            session.application_description().application_uri.as_ref(),
            &self.budget,
        )
    }

    pub(crate) fn set_monitoring_mode(
        &self,
        session_id: u32,
        subscription_id: u32,
        monitoring_mode: MonitoringMode,
        items: Vec<u32>,
    ) -> Result<Vec<(StatusCode, MonitoredItemRef)>, StatusCode> {
        let mut lck = trace_write_lock!(self.inner);
        let Some(cache) = lck.session_subscriptions.get(&session_id).cloned() else {
            return Err(StatusCode::BadNoSubscription);
        };

        let mut cache_lck = cache.lock();
        let result = cache_lck.set_monitoring_mode(subscription_id, monitoring_mode, items);

        if let Ok(res) = &result {
            for (status, rf) in res {
                if status.is_good() {
                    let key = MonitoredItemKeyRef {
                        id: rf.node_id().into(),
                        attribute_id: rf.attribute(),
                    };
                    if let Some(it) = lck
                        .monitored_items
                        .get_mut(&key)
                        .and_then(|it| it.get_mut(&rf.handle()))
                    {
                        it.enabled = !matches!(monitoring_mode, MonitoringMode::Disabled);
                    }
                }
            }
        }
        result
    }

    pub(crate) fn set_triggering(
        &self,
        session_id: u32,
        subscription_id: u32,
        triggering_item_id: u32,
        links_to_add: Vec<u32>,
        links_to_remove: Vec<u32>,
    ) -> Result<(Vec<StatusCode>, Vec<StatusCode>), StatusCode> {
        let Some(cache) = ({
            let lck = trace_read_lock!(self.inner);
            lck.session_subscriptions.get(&session_id).cloned()
        }) else {
            return Err(StatusCode::BadNoSubscription);
        };

        let mut cache_lck = cache.lock();
        cache_lck.set_triggering(
            subscription_id,
            triggering_item_id,
            links_to_add,
            links_to_remove,
        )
    }

    pub(crate) fn delete_monitored_items(
        &self,
        session_id: u32,
        subscription_id: u32,
        items: &[u32],
    ) -> Result<Vec<(StatusCode, MonitoredItemRef)>, StatusCode> {
        let mut lck = trace_write_lock!(self.inner);
        let Some(cache) = lck.session_subscriptions.get(&session_id).cloned() else {
            return Err(StatusCode::BadNoSubscription);
        };

        let mut cache_lck = cache.lock();
        let result = cache_lck.delete_monitored_items(subscription_id, items);
        if let Ok(res) = &result {
            for (status, rf) in res {
                if status.is_good() {
                    let key = MonitoredItemKeyRef {
                        id: rf.node_id().into(),
                        attribute_id: rf.attribute(),
                    };
                    if let Some(it) = lck.monitored_items.get_mut(&key) {
                        it.remove(&rf.handle());
                    }
                }
            }
        }
        result
    }

    pub(crate) fn delete_subscriptions(
        &self,
        session_id: u32,
        ids: &[u32],
        info: &ServerInfo,
    ) -> Result<Vec<(StatusCode, Vec<MonitoredItemRef>)>, StatusCode> {
        let mut lck = trace_write_lock!(self.inner);
        let Some(cache) = lck.session_subscriptions.get(&session_id).cloned() else {
            return Err(StatusCode::BadNoSubscription);
        };
        let mut cache_lck = cache.lock();
        for id in ids {
            if cache_lck.contains(*id) {
                lck.subscription_to_session.remove(id);
            }
        }
        info.diagnostics
            .set_current_subscription_count(lck.subscription_to_session.len() as u32);
        let result = cache_lck.delete_subscriptions(ids);

        for (status, item_res) in &result {
            if !status.is_good() {
                continue;
            }

            for rf in item_res {
                if rf.attribute() == AttributeId::EventNotifier {
                    let key = MonitoredItemKeyRef {
                        id: rf.node_id().into(),
                        attribute_id: rf.attribute(),
                    };
                    if let Some(it) = lck.monitored_items.get_mut(&key) {
                        it.remove(&rf.handle());
                    }
                }
            }
        }

        Ok(result)
    }

    pub(crate) fn get_session_subscription_ids(&self, session_id: u32) -> Vec<u32> {
        let Some(cache) = ({
            let lck = trace_read_lock!(self.inner);
            lck.session_subscriptions.get(&session_id).cloned()
        }) else {
            return Vec::new();
        };

        let cache_lck = cache.lock();
        cache_lck.subscription_ids()
    }

    pub(crate) fn transfer(
        &self,
        req: &TransferSubscriptionsRequest,
        context: &RequestContext,
    ) -> opcua_types::EncodingResult<opcua_types::admission::Decoded<TransferSubscriptionsResponse>>
    {
        let key = self.session_key(&context.session)?;
        let ids = req.subscription_ids.as_deref().unwrap_or_default();
        let scope = opcua_types::admission::DecodeScope::new(&self.budget);
        let mut results = scope.vector::<TransferResult>(ids.len())?;
        results.resize_with(ids.len(), || TransferResult {
            status_code: StatusCode::BadSubscriptionIdInvalid,
            available_sequence_numbers: None,
        });
        {
            let mut lock = trace_write_lock!(self.inner);
            if !lock.session_subscriptions.contains_key(&context.session_id) {
                lock.session_subscriptions.try_reserve(1).map_err(|_| {
                    opcua_types::Error::new(
                        StatusCode::BadOutOfMemory,
                        "Cannot reserve the target session index",
                    )
                })?;
            }
            let target = match lock.session_subscriptions.entry(context.session_id) {
                Entry::Occupied(entry) => entry.get().clone(),
                Entry::Vacant(entry) => {
                    let prepared = SharedDecoded::build(DecodeScope::new(&self.budget), |_| {
                        Ok(Mutex::new(SessionSubscriptions::new(
                            self.limits,
                            key.clone(),
                            Arc::clone(&context.session),
                            context.info.type_tree_getter.get_type_tree_static(context),
                            &self.budget,
                        )?))
                    })?;
                    entry.insert(prepared).clone()
                }
            };
            let mut target = target.lock();
            for (index, id) in ids.iter().enumerate() {
                let result = &mut results[index];
                let Some(owner) = lock.subscription_to_session.get(id).copied() else {
                    continue;
                };
                if owner == context.session_id {
                    match target.available_sequence_numbers(*id, &scope) {
                        Ok(sequences) => {
                            result.status_code = StatusCode::Good;
                            result.available_sequence_numbers = sequences;
                        }
                        Err(error) => result.status_code = error.status(),
                    }
                    continue;
                }
                let Some(source) = lock.session_subscriptions.get(&owner).cloned() else {
                    continue;
                };
                let mut source = source.lock();
                if !source.persistent_key().is_equivalent_for_transfer(&key) {
                    result.status_code = StatusCode::BadUserAccessDenied;
                    continue;
                }
                match source.transfer_subscription_to(
                    &mut target,
                    *id,
                    req.send_initial_values,
                    &scope,
                ) {
                    Ok(transferred) => *result = transferred,
                    Err(status) => {
                        result.status_code = status;
                        continue;
                    }
                }
                lock.subscription_to_session.insert(*id, context.session_id);
            }
        }
        Ok(scope.finish(TransferSubscriptionsResponse {
            response_header: ResponseHeader::new_good(&req.request_header),
            results: Some(results),
            diagnostic_infos: None,
        }))
    }
}

pub(crate) struct PendingPublish {
    pub response: tokio::sync::oneshot::Sender<
        opcua_types::admission::Decoded<crate::session::response::Response>,
    >,
    pub request_id: u32,
    pub encoding: opcua_types::admission::shared::SharedDecoded<opcua_types::ContextOwned>,
    pub request: opcua_types::admission::Decoded<Box<PublishRequest>>,
    pub ack_results: Option<opcua_types::admission::Decoded<Vec<StatusCode>>>,
    pub deadline: Instant,
}

struct NonAckedPublish {
    message: opcua_types::admission::shared::SharedDecoded<NotificationMessage>,
    subscription_id: u32,
    sent_at: Instant,
}

/// Immutable persistent identity backing is shared only through its admitted owner.
#[derive(Debug)]
struct PersistentSessionKey {
    token: UserToken,
    security_mode: MessageSecurityMode,
    application_uri: String,
}

impl PersistentSessionKey {
    /// Retain the existing principal and admit the application URI before copying it.
    fn new(
        token: &UserToken,
        security_mode: MessageSecurityMode,
        application_uri: &str,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> opcua_types::EncodingResult<SharedDecoded<Self>> {
        if !token.is_admitted_by(budget) {
            return Err(opcua_types::Error::new(
                StatusCode::BadInvalidArgument,
                "Persistent identity principal belongs to another allocation domain",
            ));
        }
        SharedDecoded::build(DecodeScope::new(budget), |scope| {
            scope.reserve_array::<u8>(application_uri.len())?;
            Ok(Self {
                token: token.clone(),
                security_mode,
                application_uri: application_uri.to_owned(),
            })
        })
    }

    fn is_equivalent_for_transfer(&self, other: &PersistentSessionKey) -> bool {
        if self.token.is_anonymous() {
            other.token.is_anonymous()
                && matches!(
                    other.security_mode,
                    MessageSecurityMode::Sign | MessageSecurityMode::SignAndEncrypt
                )
                && self.application_uri == other.application_uri
        } else {
            other.token == self.token
        }
    }
}

/// Timing facts captured from one request and its subscription snapshot for item creation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MonitoredItemTiming {
    /// Timestamp projection requested by this creation operation.
    pub timestamps_to_return: opcua_types::TimestampsToReturn,
    /// Publishing period used only to resolve this operation's requested sampling default.
    pub publishing_interval: std::time::Duration,
}

#[cfg(test)]
mod persistent_identity_owner_contract_tests {
    use super::*;

    /// Keep the original principal and URI backing through the last key observer.
    #[test]
    fn persistent_identity_key_original_domain_refusal_recovery_and_last_owner(
    ) -> opcua_types::EncodingResult<()> {
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(16_384).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let baseline = budget.used_bytes();
        let principal = "original-operator-identity".repeat(16);
        let token = UserToken::new(&principal, &budget)?;
        let uri = "urn:ng:original-application-identity".repeat(16);
        let principal_credit = budget.used_bytes();
        assert!(principal_credit >= baseline + principal.len());
        let blocker = budget
            .reserve(budget.limit() - principal_credit)
            .ok_or_else(|| {
                opcua_types::Error::new(
                    StatusCode::BadInternalError,
                    "Cannot fill identity test domain",
                )
            })?;
        assert!(
            matches!(PersistentSessionKey::new(&token,MessageSecurityMode::Sign,&uri,&budget),
            Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(blocker);
        assert_eq!(budget.used_bytes(), principal_credit);
        let key = PersistentSessionKey::new(&token, MessageSecurityMode::Sign, &uri, &budget)?;
        assert!(key.is_admitted_by(&budget));
        let used = budget.used_bytes();
        assert!(
            used >= principal_credit + key.application_uri.capacity(),
            "the application URI backing must retain its original byte credit"
        );
        let principal_backing = token.as_ref().as_ptr();
        let uri_backing = key.application_uri.as_ptr();
        let observer = key.clone();
        drop(key);
        drop(token);
        assert_eq!(budget.used_bytes(), used);
        assert!(observer.is_admitted_by(&budget));
        assert_eq!(observer.token.as_ref(), principal.as_str());
        assert_eq!(observer.token.as_ref().as_ptr(), principal_backing);
        assert_eq!(observer.application_uri, uri);
        assert_eq!(observer.application_uri.as_ptr(), uri_backing);

        let principal_observer = observer.token.clone();
        drop(observer);
        assert_eq!(budget.used_bytes(), principal_credit);
        drop(principal_observer);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    /// Identity ownership migration preserves the existing precise anonymous/named transfer policy.
    #[test]
    fn persistent_identity_transfer_policy_retains_security_uri_and_user_semantics(
    ) -> opcua_types::EncodingResult<()> {
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(16_384).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let anonymous = UserToken::new(crate::ANONYMOUS_USER_TOKEN_ID, &budget)?;
        let source = PersistentSessionKey::new(
            &anonymous,
            MessageSecurityMode::None,
            "urn:ng:source",
            &budget,
        )?;
        for (mode, uri, user, expected) in [
            (
                MessageSecurityMode::Sign,
                "urn:ng:source",
                crate::ANONYMOUS_USER_TOKEN_ID,
                true,
            ),
            (
                MessageSecurityMode::SignAndEncrypt,
                "urn:ng:source",
                crate::ANONYMOUS_USER_TOKEN_ID,
                true,
            ),
            (
                MessageSecurityMode::None,
                "urn:ng:source",
                crate::ANONYMOUS_USER_TOKEN_ID,
                false,
            ),
            (
                MessageSecurityMode::Sign,
                "urn:ng:other",
                crate::ANONYMOUS_USER_TOKEN_ID,
                false,
            ),
            (
                MessageSecurityMode::Sign,
                "urn:ng:source",
                "operator-a",
                false,
            ),
        ] {
            let target =
                PersistentSessionKey::new(&UserToken::new(user, &budget)?, mode, uri, &budget)?;
            assert_eq!(source.is_equivalent_for_transfer(&target), expected);
        }
        let named = PersistentSessionKey::new(
            &UserToken::new("operator-a", &budget)?,
            MessageSecurityMode::Sign,
            "urn:ng:source",
            &budget,
        )?;
        let same = PersistentSessionKey::new(
            &UserToken::new("operator-a", &budget)?,
            MessageSecurityMode::None,
            "urn:ng:other",
            &budget,
        )?;
        let other = PersistentSessionKey::new(
            &UserToken::new("operator-b", &budget)?,
            MessageSecurityMode::Sign,
            "urn:ng:source",
            &budget,
        )?;
        assert!(named.is_equivalent_for_transfer(&same));
        assert!(!named.is_equivalent_for_transfer(&other));
        drop((source, named, same, other));
        drop(anonymous);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
