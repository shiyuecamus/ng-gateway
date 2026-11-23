use opcua_types::admission::{
    buffer::{AdmittedRing, StagedVec},
    cloning::AdmittedClone,
    shared::SharedDecoded,
    DecodeScope, Decoded,
};
use std::{
    cmp::Reverse,
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    monitored_item::MonitoredItem,
    notify::{Delivery, NotificationOutcome, Payload},
    subscription::{
        MonitoredItemHandle, Subscription, SubscriptionSpecification, TickReason, TickResult,
    },
    CreateMonitoredItem, NonAckedPublish, PendingPublish, PersistentSessionKey,
};
use hashbrown::{HashMap, HashSet};
use opcua_nodes::TypeTree;

use crate::{
    info::ServerInfo,
    node_manager::{MonitoredItemRef, MonitoredItemUpdateRef, TypeTreeForUserStatic},
    session::{instance::Session, response::Response},
    SubscriptionLimits,
};
use opcua_core::sync::RwLock;
use opcua_types::extension_object::ExtensionObject;
use opcua_types::{
    AttributeId, CreateSubscriptionRequest, CreateSubscriptionResponse, DateTime, DateTimeUtc,
    EncodingResult, Error, ModifySubscriptionRequest, ModifySubscriptionResponse,
    MonitoredItemCreateResult, MonitoredItemModifyRequest, MonitoredItemModifyResult,
    MonitoringMode, NodeId, NotificationMessage, PublishRequest, PublishResponse, RepublishRequest,
    RepublishResponse, ResponseHeader, SetPublishingModeRequest, SetPublishingModeResponse,
    StatusCode, TimestampsToReturn,
};

struct PublicationRoute {
    subscription_id: u32,
    priority: u8,
    refused: bool,
}

struct PreparedPublish {
    response: Decoded<Response>,
    retransmission: Option<NonAckedPublish>,
}

/// Subscriptions belonging to a single session. Note that they are technically _owned_ by
/// a user token, which means that they can be transfered to a different session.
pub struct SessionSubscriptions {
    /// Identity token of the user that created the subscription, used for transfer subscriptions.
    key: SharedDecoded<PersistentSessionKey>,
    /// Subscriptions associated with the session.
    subscriptions: HashMap<u32, Subscription>,
    /// Publish request queue (requests by the client on the session)
    publish_request_queue: AdmittedRing<PendingPublish>,
    /// Notifications that have been sent but have yet to be acknowledged (retransmission queue).
    retransmission_queue: AdmittedRing<NonAckedPublish>,
    /// Configured limits on subscriptions.
    limits: SubscriptionLimits,
    budget: ng_gateway_runtime::admission::ByteBudget,
    last_publication: Option<u32>,

    /// Static reference to the session owning this, required to cleanly handle deletion.
    session: Arc<RwLock<Session>>,
    /// Static reference to the type-tree for the user owning this.
    type_tree_for_user: Arc<dyn TypeTreeForUserStatic>,
}

impl SessionSubscriptions {
    pub(super) fn new(
        limits: SubscriptionLimits,
        key: SharedDecoded<PersistentSessionKey>,
        session: Arc<RwLock<Session>>,
        type_tree_for_user: Arc<dyn TypeTreeForUserStatic>,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> EncodingResult<Self> {
        if !key.is_admitted_by(budget) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Persistent subscription identity belongs to another allocation domain",
            ));
        }
        let pending = limits.max_pending_publish_requests.max(1);
        let retransmission = pending.checked_mul(2).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Retransmission count bound overflow",
            )
        })?;
        let scope = DecodeScope::new(budget);
        let publish_request_queue = AdmittedRing::new(&scope, pending, pending)?;
        let retransmission_queue = AdmittedRing::new(&scope, retransmission, retransmission)?;
        Ok(Self {
            key,
            subscriptions: HashMap::new(),
            publish_request_queue,
            retransmission_queue,
            limits,
            budget: budget.clone(),
            last_publication: None,
            session,
            type_tree_for_user,
        })
    }

    fn max_publish_requests(&self) -> usize {
        self.limits
            .max_pending_publish_requests
            .min(
                self.subscriptions
                    .len()
                    .saturating_mul(self.limits.max_publish_requests_per_subscription),
            )
            .max(1)
    }

    pub(super) fn is_ready_to_delete(&self) -> bool {
        self.subscriptions.is_empty() && self.publish_request_queue.is_empty()
    }

    /// Prepare both destination storage and exact post-eviction reply before moving authority.
    pub(super) fn transfer_subscription_to(
        &mut self,
        target: &mut Self,
        subscription_id: u32,
        initial_values: bool,
        response_scope: &DecodeScope,
    ) -> Result<opcua_types::TransferResult, StatusCode> {
        if !self.subscriptions.contains_key(&subscription_id) {
            return Err(StatusCode::BadSubscriptionIdInvalid);
        }
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(&self.budget, &target.budget)
        {
            return Err(StatusCode::BadInvalidArgument);
        }
        if target.subscriptions.contains_key(&subscription_id) {
            return Err(StatusCode::BadInvalidState);
        }
        if target.subscriptions.len() >= target.limits.max_subscriptions_per_session {
            return Err(StatusCode::BadTooManySubscriptions);
        }
        let source_count = self
            .retransmission_queue
            .iter()
            .filter(|value| value.subscription_id == subscription_id)
            .count();
        let count = target
            .retransmission_queue
            .len()
            .checked_add(source_count)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let temporary = DecodeScope::new(&self.budget);
        let mut staged = StagedVec::new(&temporary, count).map_err(StatusCode::from)?;
        for (order, value) in target
            .retransmission_queue
            .iter()
            .chain(
                self.retransmission_queue
                    .iter()
                    .filter(|value| value.subscription_id == subscription_id),
            )
            .enumerate()
        {
            staged
                .push_with(|| {
                    Ok((
                        order,
                        NonAckedPublish {
                            subscription_id: value.subscription_id,
                            message: value.message.clone(),
                            sent_at: value.sent_at,
                        },
                    ))
                })
                .map_err(StatusCode::from)?;
        }
        staged
            .as_mut()
            .sort_unstable_by(|a, b| a.1.sent_at.cmp(&b.1.sent_at).then_with(|| a.0.cmp(&b.0)));
        let capacity = target.retransmission_queue.capacity();
        let mut replacement =
            AdmittedRing::new(&temporary, capacity, capacity).map_err(StatusCode::from)?;
        for (_, message) in staged.into_iter().skip(count.saturating_sub(capacity)) {
            replacement
                .push_back(message)
                .map_err(|_| StatusCode::BadInternalError)?;
        }
        let sequence_count = replacement
            .iter()
            .filter(|value| value.subscription_id == subscription_id)
            .count();
        let available_sequence_numbers = if sequence_count == 0 {
            None
        } else {
            let mut numbers = response_scope
                .vector::<u32>(sequence_count)
                .map_err(StatusCode::from)?;
            numbers.extend(
                replacement
                    .iter()
                    .filter(|value| value.subscription_id == subscription_id)
                    .map(|value| value.message.sequence_number),
            );
            Some(numbers)
        };
        target
            .subscriptions
            .try_reserve(1)
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        let Some(mut subscription) = self.subscriptions.remove(&subscription_id) else {
            return Err(StatusCode::BadSubscriptionIdInvalid);
        };
        subscription.reset_lifetime_counter();
        if initial_values {
            subscription.set_resend_data();
        }
        self.retransmission_queue
            .retain(|message| message.subscription_id != subscription_id);
        target.retransmission_queue = replacement;
        target.subscriptions.insert(subscription_id, subscription);
        Ok(opcua_types::TransferResult {
            status_code: StatusCode::Good,
            available_sequence_numbers,
        })
    }

    /// Return `true` if the session has a subscription with ID given by
    /// `sub_id`.
    pub fn contains(&self, sub_id: u32) -> bool {
        self.subscriptions.contains_key(&sub_id)
    }

    /// Return a vector of all the subscription IDs in this session.
    pub fn subscription_ids(&self) -> Vec<u32> {
        self.subscriptions.keys().copied().collect()
    }

    /// Get a mutable reference to a subscription by ID.
    pub fn get_mut(&mut self, subscription_id: u32) -> Option<&mut Subscription> {
        self.subscriptions.get_mut(&subscription_id)
    }

    /// Get a reference to a subscription by ID.
    pub fn get(&self, subscription_id: u32) -> Option<&Subscription> {
        self.subscriptions.get(&subscription_id)
    }

    pub(super) fn create_subscription(
        &mut self,
        request: &CreateSubscriptionRequest,
        info: &ServerInfo,
    ) -> Result<CreateSubscriptionResponse, StatusCode> {
        if self.subscriptions.len() >= self.limits.max_subscriptions_per_session {
            return Err(StatusCode::BadTooManySubscriptions);
        }
        let subscription_id = info.subscription_id_handle.next();

        let (revised_publishing_interval, revised_max_keep_alive_count, revised_lifetime_count) =
            Self::revise_subscription_values(
                info,
                request.requested_publishing_interval,
                request.requested_max_keep_alive_count,
                request.requested_lifetime_count,
            );

        if !request.requested_publishing_interval.is_finite() {
            return Err(StatusCode::BadOutOfRange);
        }
        let publishing_interval = Duration::try_from_secs_f64(revised_publishing_interval / 1000.0)
            .map_err(|_| StatusCode::BadOutOfRange)?;
        let subscription = Subscription::new(
            SubscriptionSpecification {
                id: subscription_id,
                publishing_enabled: request.publishing_enabled,
                publishing_interval,
                lifetime_counter: revised_lifetime_count,
                keep_alive_counter: revised_max_keep_alive_count,
                priority: request.priority,
                max_queued_notifications: self.limits.max_queued_notifications,
                max_notifications_per_publish: self
                    .revise_max_notifications_per_publish(request.max_notifications_per_publish),
            },
            &self.budget,
        )
        .map_err(StatusCode::from)?;
        self.subscriptions.insert(subscription.id(), subscription);
        Ok(CreateSubscriptionResponse {
            response_header: ResponseHeader::new_good(&request.request_header),
            subscription_id,
            revised_publishing_interval,
            revised_lifetime_count,
            revised_max_keep_alive_count,
        })
    }

    pub(super) fn modify_subscription(
        &mut self,
        request: &ModifySubscriptionRequest,
        info: &ServerInfo,
    ) -> Result<ModifySubscriptionResponse, StatusCode> {
        let max_notifications_per_publish =
            self.revise_max_notifications_per_publish(request.max_notifications_per_publish);
        let Some(subscription) = self.subscriptions.get_mut(&request.subscription_id) else {
            return Err(StatusCode::BadSubscriptionIdInvalid);
        };

        let (revised_publishing_interval, revised_max_keep_alive_count, revised_lifetime_count) =
            Self::revise_subscription_values(
                info,
                request.requested_publishing_interval,
                request.requested_max_keep_alive_count,
                request.requested_lifetime_count,
            );

        subscription.set_publishing_interval(Duration::from_micros(
            (revised_publishing_interval * 1000.0) as u64,
        ));
        subscription.set_max_keep_alive_counter(revised_max_keep_alive_count);
        subscription.set_max_lifetime_counter(revised_lifetime_count);
        subscription.set_priority(request.priority);
        subscription.reset_lifetime_counter();
        subscription.reset_keep_alive_counter();
        subscription.set_max_notifications_per_publish(max_notifications_per_publish);

        Ok(ModifySubscriptionResponse {
            response_header: ResponseHeader::new_good(&request.request_header),
            revised_publishing_interval,
            revised_lifetime_count,
            revised_max_keep_alive_count,
        })
    }

    pub(super) fn set_publishing_mode(
        &mut self,
        request: &SetPublishingModeRequest,
    ) -> Result<SetPublishingModeResponse, StatusCode> {
        let Some(ids) = &request.subscription_ids else {
            return Err(StatusCode::BadNothingToDo);
        };
        if ids.is_empty() {
            return Err(StatusCode::BadNothingToDo);
        }

        let mut results = Vec::new();
        for id in ids {
            results.push(match self.subscriptions.get_mut(id) {
                Some(sub) => {
                    sub.set_publishing_enabled(request.publishing_enabled);
                    sub.reset_lifetime_counter();
                    StatusCode::Good
                }
                None => StatusCode::BadSubscriptionIdInvalid,
            })
        }
        Ok(SetPublishingModeResponse {
            response_header: ResponseHeader::new_good(&request.request_header),
            results: Some(results),
            diagnostic_infos: None,
        })
    }

    pub(super) fn republish(
        &self,
        request: &RepublishRequest,
    ) -> Result<Decoded<RepublishResponse>, StatusCode> {
        let msg = self.find_notification_message(
            request.subscription_id,
            request.retransmit_sequence_number,
        )?;
        let scope = DecodeScope::new(&self.budget);
        let notification_message = msg.as_ref().try_clone(&scope).map_err(StatusCode::from)?;
        Ok(scope.finish(RepublishResponse {
            response_header: ResponseHeader::new_good(&request.request_header),
            notification_message,
        }))
    }

    pub(super) fn create_monitored_items(
        &mut self,
        subscription_id: u32,
        requests: &[CreateMonitoredItem],
    ) -> Result<Decoded<Vec<MonitoredItemCreateResult>>, StatusCode> {
        let Some(sub) = self.subscriptions.get_mut(&subscription_id) else {
            return Err(StatusCode::BadSubscriptionIdInvalid);
        };
        let scope = DecodeScope::new(&self.budget);
        let mut results = scope
            .vector::<MonitoredItemCreateResult>(requests.len())
            .map_err(StatusCode::from)?;
        let staging = DecodeScope::new(&self.budget);
        let mut ready = staging
            .vector::<MonitoredItem>(requests.len())
            .map_err(StatusCode::from)?;
        for item in requests {
            let filter_result = match item.filter_res() {
                Some(report) => ExtensionObject::build(DecodeScope::new(&self.budget), |scope| {
                    report.try_clone(scope)
                })
                .map_err(StatusCode::from)?,
                None => ExtensionObject::null(),
            };
            let created = if item.status_code().is_good() {
                Some(MonitoredItem::new(item))
            } else {
                None
            };
            let result = match created {
                Some(Ok(new_item)) => {
                    let result = MonitoredItemCreateResult {
                        status_code: StatusCode::Good,
                        monitored_item_id: new_item.id(),
                        revised_sampling_interval: new_item.sampling_interval(),
                        revised_queue_size: u32::try_from(new_item.queue_size())
                            .map_err(|_| StatusCode::BadOutOfRange)?,
                        filter_result,
                    };
                    ready.push(new_item);
                    result
                }
                result => MonitoredItemCreateResult {
                    status_code: match result {
                        Some(Err(error)) => error.status(),
                        _ => item.status_code(),
                    },
                    monitored_item_id: 0,
                    revised_sampling_interval: item.sampling_interval(),
                    revised_queue_size: u32::try_from(item.queue_size())
                        .map_err(|_| StatusCode::BadOutOfRange)?,
                    filter_result,
                },
            };
            results.push(result);
        }
        sub.reserve_monitored(ready.len())?;
        for item in ready {
            sub.insert(item.id(), item);
        }
        drop(staging);
        Ok(scope.finish(results))
    }

    pub(super) fn modify_monitored_items(
        &mut self,
        subscription_id: u32,
        info: &ServerInfo,
        timestamps_to_return: TimestampsToReturn,
        requests: Vec<MonitoredItemModifyRequest>,
        type_tree: &dyn TypeTree,
    ) -> Result<Vec<MonitoredItemUpdateRef>, StatusCode> {
        let Some(sub) = self.subscriptions.get_mut(&subscription_id) else {
            return Err(StatusCode::BadSubscriptionIdInvalid);
        };
        let publishing_interval = sub.publishing_interval();
        let mut results = Vec::with_capacity(requests.len());
        for request in requests {
            if let Some(item) = sub.get_mut(&request.monitored_item_id) {
                let (filter_result, status) = item
                    .modify(
                        info,
                        timestamps_to_return,
                        &request,
                        type_tree,
                        publishing_interval,
                    )
                    .map_err(StatusCode::from)?;
                let filter_result = match filter_result {
                    Some(report) => {
                        ExtensionObject::build(DecodeScope::new(&self.budget), |scope| {
                            report.as_ref().try_clone(scope)
                        })
                        .map_err(StatusCode::from)?
                    }
                    None => ExtensionObject::null(),
                };

                results.push(MonitoredItemUpdateRef::new(
                    MonitoredItemHandle {
                        subscription_id,
                        monitored_item_id: item.id(),
                    },
                    item.item_to_monitor().node_id.clone(),
                    item.item_to_monitor().attribute_id,
                    MonitoredItemModifyResult {
                        status_code: status,
                        revised_sampling_interval: item.sampling_interval(),
                        revised_queue_size: item.queue_size() as u32,
                        filter_result,
                    },
                    item.sampling_period(),
                ));
            } else {
                results.push(MonitoredItemUpdateRef::new(
                    MonitoredItemHandle {
                        subscription_id,
                        monitored_item_id: request.monitored_item_id,
                    },
                    NodeId::null(),
                    AttributeId::NodeId,
                    MonitoredItemModifyResult {
                        status_code: StatusCode::BadMonitoredItemIdInvalid,
                        revised_sampling_interval: 0.0,
                        revised_queue_size: 0,
                        filter_result: ExtensionObject::null(),
                    },
                    Duration::ZERO,
                ));
            }
        }

        Ok(results)
    }

    pub(super) fn set_monitoring_mode(
        &mut self,
        subscription_id: u32,
        monitoring_mode: MonitoringMode,
        items: Vec<u32>,
    ) -> Result<Vec<(StatusCode, MonitoredItemRef)>, StatusCode> {
        let Some(sub) = self.subscriptions.get_mut(&subscription_id) else {
            return Err(StatusCode::BadSubscriptionIdInvalid);
        };
        let mut results = Vec::with_capacity(items.len());
        for id in items {
            let handle = MonitoredItemHandle {
                subscription_id,
                monitored_item_id: id,
            };
            if let Some(item) = sub.get_mut(&id) {
                results.push((
                    StatusCode::Good,
                    MonitoredItemRef::new(
                        handle,
                        item.item_to_monitor().node_id.clone(),
                        item.item_to_monitor().attribute_id,
                    ),
                ));
                item.set_monitoring_mode(monitoring_mode);
            } else {
                results.push((
                    StatusCode::BadMonitoredItemIdInvalid,
                    MonitoredItemRef::new(handle, NodeId::null(), AttributeId::NodeId),
                ));
            }
        }
        Ok(results)
    }

    fn filter_links(links: Vec<u32>, sub: &Subscription) -> (Vec<u32>, Vec<StatusCode>) {
        let mut to_apply = Vec::with_capacity(links.len());
        let mut results = Vec::with_capacity(links.len());

        for link in links {
            if sub.contains_key(&link) {
                to_apply.push(link);
                results.push(StatusCode::Good);
            } else {
                results.push(StatusCode::BadMonitoredItemIdInvalid);
            }
        }
        (to_apply, results)
    }

    pub(super) fn set_triggering(
        &mut self,
        subscription_id: u32,
        triggering_item_id: u32,
        links_to_add: Vec<u32>,
        links_to_remove: Vec<u32>,
    ) -> Result<(Vec<StatusCode>, Vec<StatusCode>), StatusCode> {
        let Some(sub) = self.subscriptions.get_mut(&subscription_id) else {
            return Err(StatusCode::BadSubscriptionIdInvalid);
        };
        if !sub.contains_key(&triggering_item_id) {
            return Err(StatusCode::BadMonitoredItemIdInvalid);
        }

        let (to_add, add_results) = Self::filter_links(links_to_add, sub);
        let (to_remove, remove_results) = Self::filter_links(links_to_remove, sub);

        let item = sub.get_mut(&triggering_item_id).unwrap();

        item.set_triggering(&to_add, &to_remove);

        Ok((add_results, remove_results))
    }

    pub(super) fn delete_monitored_items(
        &mut self,
        subscription_id: u32,
        items: &[u32],
    ) -> Result<Vec<(StatusCode, MonitoredItemRef)>, StatusCode> {
        let Some(sub) = self.subscriptions.get_mut(&subscription_id) else {
            return Err(StatusCode::BadSubscriptionIdInvalid);
        };
        let mut results = Vec::with_capacity(items.len());
        for id in items {
            let handle = MonitoredItemHandle {
                subscription_id,
                monitored_item_id: *id,
            };
            if let Some(item) = sub.remove(id) {
                results.push((
                    StatusCode::Good,
                    MonitoredItemRef::new(
                        handle,
                        item.item_to_monitor().node_id.clone(),
                        item.item_to_monitor().attribute_id,
                    ),
                ));
            } else {
                results.push((
                    StatusCode::BadMonitoredItemIdInvalid,
                    MonitoredItemRef::new(handle, NodeId::null(), AttributeId::NodeId),
                ))
            }
        }
        Ok(results)
    }

    pub(super) fn delete_subscriptions(
        &mut self,
        ids: &[u32],
    ) -> Vec<(StatusCode, Vec<MonitoredItemRef>)> {
        let id_set: HashSet<_> = ids.iter().copied().collect();
        let mut result = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(mut sub) = self.subscriptions.remove(id) else {
                result.push((StatusCode::BadSubscriptionIdInvalid, Vec::new()));
                continue;
            };

            let items = sub
                .drain()
                .map(|item| {
                    MonitoredItemRef::new(
                        MonitoredItemHandle {
                            subscription_id: *id,
                            monitored_item_id: item.1.id(),
                        },
                        item.1.item_to_monitor().node_id.clone(),
                        item.1.item_to_monitor().attribute_id,
                    )
                })
                .collect();

            result.push((StatusCode::Good, items))
        }

        self.retransmission_queue
            .retain(|r| !id_set.contains(&r.subscription_id));

        result
    }

    /// This function takes the requested values passed in a create / modify and returns revised
    /// values that conform to the server's limits. For simplicity the return type is a tuple
    fn revise_subscription_values(
        info: &ServerInfo,
        requested_publishing_interval: f64,
        requested_max_keep_alive_count: u32,
        requested_lifetime_count: u32,
    ) -> (f64, u32, u32) {
        let revised_publishing_interval = f64::max(
            requested_publishing_interval,
            info.config.limits.subscriptions.min_publishing_interval_ms,
        );
        let revised_max_keep_alive_count = if requested_max_keep_alive_count
            > info.config.limits.subscriptions.max_keep_alive_count
        {
            info.config.limits.subscriptions.max_keep_alive_count
        } else if requested_max_keep_alive_count == 0 {
            info.config.limits.subscriptions.default_keep_alive_count
        } else {
            requested_max_keep_alive_count
        };
        // Lifetime count must exceed keep alive count by at least a multiple of
        let min_lifetime_count = revised_max_keep_alive_count * 3;
        let revised_lifetime_count = if requested_lifetime_count < min_lifetime_count {
            min_lifetime_count
        } else if requested_lifetime_count > info.config.limits.subscriptions.max_lifetime_count {
            info.config.limits.subscriptions.max_lifetime_count
        } else {
            requested_lifetime_count
        };
        (
            revised_publishing_interval,
            revised_max_keep_alive_count,
            revised_lifetime_count,
        )
    }

    fn revise_max_notifications_per_publish(&self, inp: u32) -> u64 {
        if self.limits.max_notifications_per_publish == 0 {
            inp as u64
        } else if inp == 0 || inp as u64 > self.limits.max_notifications_per_publish {
            self.limits.max_notifications_per_publish
        } else {
            inp as u64
        }
    }

    pub(crate) fn enqueue_publish_request(
        &mut self,
        now: &DateTimeUtc,
        now_instant: Instant,
        mut request: PendingPublish,
    ) {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            request.encoding.allocation_budget(),
            &self.budget,
        ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            request.request.allocation_budget(),
            &self.budget,
        ) {
            let response = Response::fault(
                request.request.request_header.request_handle,
                StatusCode::BadInvalidArgument,
                request.request_id,
                &request.encoding,
            );
            let _ = request.response.send(response);
            return;
        }
        if self.publish_request_queue.len() >= self.max_publish_requests() {
            // Tick to trigger publish, maybe remove a request to make space for new one
            let _ = self.tick(now, now_instant, TickReason::ReceivePublishRequest);
        }

        if self.publish_request_queue.len() >= self.max_publish_requests() {
            // Pop the oldest publish request from the queue and return it with an error
            if let Some(req) = self.publish_request_queue.pop_front() {
                // A disconnected receiver already retired its association; no response is retained.
                let response = Response::fault(
                    req.request.request_header.request_handle,
                    StatusCode::BadTooManyPublishRequests,
                    req.request_id,
                    &req.encoding,
                );
                let _ = req.response.send(response);
            }
        }

        request.ack_results = match self.process_subscription_acks(&request.request) {
            Ok(results) => results,
            Err(error) => {
                let response = Response::fault(
                    request.request.request_header.request_handle,
                    error.status(),
                    request.request_id,
                    &request.encoding,
                );
                let _ = request.response.send(response);
                return;
            }
        };
        if let Err(request) = self.publish_request_queue.push_back(request) {
            let response = Response::fault(
                request.request.request_header.request_handle,
                StatusCode::BadTooManyPublishRequests,
                request.request_id,
                &request.encoding,
            );
            let _ = request.response.send(response);
            return;
        }
        self.tick(now, now_instant, TickReason::ReceivePublishRequest);
    }

    pub(crate) fn tick(
        &mut self,
        now: &DateTimeUtc,
        now_instant: Instant,
        tick_reason: TickReason,
    ) -> Vec<MonitoredItemRef> {
        let mut to_delete = Vec::new();
        if self.subscriptions.is_empty() {
            while let Some(pb) = self.publish_request_queue.pop_front() {
                let response = Response::fault(
                    pb.request.request_header.request_handle,
                    StatusCode::BadNoSubscription,
                    pb.request_id,
                    &pb.encoding,
                );
                let _ = pb.response.send(response);
            }
            return to_delete;
        }

        self.remove_expired_publish_requests(now_instant);

        let routing = DecodeScope::new(&self.budget);
        let mut routes = match routing.vector::<PublicationRoute>(self.subscriptions.len()) {
            Ok(values) => values,
            Err(error) => {
                tracing::warn!(status = %error.status(), "Publish routing admission refused; original queues retained");
                return to_delete;
            }
        };
        routes.extend(self.subscriptions.values().map(|value| PublicationRoute {
            subscription_id: value.id(),
            priority: value.priority(),
            refused: false,
        }));
        routes.sort_unstable_by_key(|route| (Reverse(route.priority), route.subscription_id));
        for route in &routes {
            let subscription_id = route.subscription_id;
            let Some(subscription) = self.subscriptions.get_mut(&subscription_id) else {
                continue;
            };
            let outcome = subscription.tick(
                now,
                now_instant,
                tick_reason,
                !self.publish_request_queue.is_empty(),
            );
            if let TickResult::AdmissionFailed(status) = outcome {
                tracing::warn!(%status, subscription_id, "Subscription retained source owners after admission refusal");
            }
            if matches!(outcome, TickResult::Expired) {
                to_delete.extend(subscription.drain().map(|(_, item)| {
                    MonitoredItemRef::new(
                        MonitoredItemHandle {
                            subscription_id,
                            monitored_item_id: item.id(),
                        },
                        item.item_to_monitor().node_id.clone(),
                        item.item_to_monitor().attribute_id,
                    )
                }));
            }
        }
        loop {
            self.remove_expired_publish_requests(Instant::now());
            if self
                .publish_request_queue
                .front()
                .is_some_and(|request| request.response.is_closed())
            {
                self.publish_request_queue.pop_front();
                continue;
            }
            if self.publish_request_queue.is_empty() {
                break;
            }
            let selected = routes
                .iter()
                .enumerate()
                .filter(|(_, route)| {
                    !route.refused
                        && self
                            .subscriptions
                            .get(&route.subscription_id)
                            .is_some_and(|subscription| subscription.next_notification().is_some())
                })
                .min_by_key(|(_, route)| {
                    (
                        Reverse(route.priority),
                        self.last_publication
                            .is_some_and(|cursor| route.subscription_id <= cursor),
                        route.subscription_id,
                    )
                })
                .map(|(index, _)| index);
            let Some(index) = selected else {
                break;
            };
            let subscription_id = routes[index].subscription_id;
            let Some(subscription) = self.subscriptions.get(&subscription_id) else {
                break;
            };
            let prepared = match self.prepare_publish(subscription, now, now_instant) {
                Ok(Some(prepared)) => prepared,
                Ok(None) => {
                    routes[index].refused = true;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(status = %error.status(), subscription_id, "Publish wire preparation refused; request and notification retained");
                    routes[index].refused = true;
                    continue;
                }
            };
            let Some(request) = self.publish_request_queue.pop_front() else {
                break;
            };
            let notification = self
                .subscriptions
                .get_mut(&subscription_id)
                .and_then(Subscription::take_notification);
            let Some(notification) = notification else {
                if self.publish_request_queue.push_front(request).is_err() {
                    tracing::error!(
                        subscription_id,
                        "Cannot restore an uncommitted Publish request"
                    );
                }
                break;
            };
            if let Some(retransmission) = prepared.retransmission {
                if self
                    .retransmission_queue
                    .push_back_evict_oldest(retransmission)
                    .is_err()
                {
                    if let Some(subscription) = self.subscriptions.get_mut(&subscription_id) {
                        if let Err(error) = subscription.restore_notification(notification) {
                            tracing::error!(status = %error.status(), subscription_id, "Cannot restore an uncommitted notification");
                        }
                    }
                    if self.publish_request_queue.push_front(request).is_err() {
                        tracing::error!(
                            subscription_id,
                            "Cannot restore an uncommitted Publish request"
                        );
                    }
                    break;
                }
            }
            self.last_publication = Some(subscription_id);
            let _ = request.response.send(prepared.response);
            if !self.publish_request_queue.is_empty() {
                if let Some(subscription) = self.subscriptions.get_mut(&subscription_id) {
                    subscription.tick(now, now_instant, TickReason::ReceivePublishRequest, true);
                }
            }
        }
        for route in routes {
            let subscription_id = route.subscription_id;
            if self
                .subscriptions
                .get(&subscription_id)
                .is_some_and(Subscription::ready_to_remove)
            {
                self.subscriptions.remove(&subscription_id);
                self.retransmission_queue
                    .retain(|message| message.subscription_id != subscription_id);
            }
        }

        to_delete
    }

    fn prepare_publish(
        &self,
        subscription: &Subscription,
        now: &DateTimeUtc,
        monotonic: Instant,
    ) -> EncodingResult<Option<PreparedPublish>> {
        let Some(request) = self.publish_request_queue.front() else {
            return Ok(None);
        };
        let Some(notification) = subscription.next_notification() else {
            return Ok(None);
        };
        let is_data = notification
            .notification_data
            .as_ref()
            .is_some_and(|values| !values.is_empty());
        let capacity = self.retransmission_queue.capacity();
        if is_data && capacity == 0 {
            return Err(Error::new(
                StatusCode::BadInvalidState,
                "Retransmission storage is unavailable",
            ));
        }
        let evict = usize::from(is_data && self.retransmission_queue.len() == capacity);
        let count = self
            .retransmission_queue
            .iter()
            .skip(evict)
            .filter(|value| value.subscription_id == subscription.id())
            .count()
            .checked_add(usize::from(is_data))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "Sequence array count overflow",
                )
            })?;
        let scope = DecodeScope::new(&self.budget);
        let available_sequence_numbers = if count == 0 {
            None
        } else {
            let mut values = scope.vector::<u32>(count)?;
            values.extend(
                self.retransmission_queue
                    .iter()
                    .skip(evict)
                    .filter(|value| value.subscription_id == subscription.id())
                    .map(|value| value.message.sequence_number),
            );
            if is_data {
                values.push(notification.sequence_number);
            }
            Some(values)
        };
        let message = notification.as_ref().try_clone(&scope)?;
        let results = request
            .ack_results
            .as_ref()
            .map(|values| values.as_ref().try_clone(&scope))
            .transpose()?;
        let value = scope.finish(PublishResponse {
            response_header: ResponseHeader::new_timestamped_service_result(
                DateTime::from(*now),
                &request.request.request_header,
                StatusCode::Good,
            ),
            subscription_id: subscription.id(),
            available_sequence_numbers,
            more_notifications: subscription.notifications_after_front(),
            notification_message: message,
            results,
            diagnostic_infos: None,
        });
        let response = Response::encode(value.as_ref(), request.request_id, &request.encoding);
        if let Some(status) = response.encoding_error() {
            return Err(Error::new(
                status,
                "Cannot admit the complete Publish wire body",
            ));
        }
        Ok(Some(PreparedPublish {
            response,
            retransmission: is_data.then(|| NonAckedPublish {
                message: notification.clone(),
                subscription_id: subscription.id(),
                sent_at: monotonic,
            }),
        }))
    }

    fn find_notification_message(
        &self,
        subscription_id: u32,
        sequence_number: u32,
    ) -> Result<SharedDecoded<NotificationMessage>, StatusCode> {
        if !self.subscriptions.contains_key(&subscription_id) {
            return Err(StatusCode::BadSubscriptionIdInvalid);
        }
        let Some(notification) = self.retransmission_queue.iter().find(|m| {
            m.subscription_id == subscription_id && m.message.sequence_number == sequence_number
        }) else {
            return Err(StatusCode::BadMessageNotAvailable);
        };
        Ok(notification.message.clone())
    }

    fn remove_expired_publish_requests(&mut self, now: Instant) {
        let mut idx = 0;
        while idx < self.publish_request_queue.len() {
            if self
                .publish_request_queue
                .get(idx)
                .is_some_and(|request| request.deadline <= now)
            {
                if let Some(req) = self.publish_request_queue.remove(idx) {
                    let response = Response::fault(
                        req.request.request_header.request_handle,
                        StatusCode::BadTimeout,
                        req.request_id,
                        &req.encoding,
                    );
                    let _ = req.response.send(response);
                }
            } else {
                idx += 1;
            }
        }
    }

    fn process_subscription_acks(
        &mut self,
        request: &PublishRequest,
    ) -> opcua_types::EncodingResult<Option<Decoded<Vec<StatusCode>>>> {
        let Some(acks) = request
            .subscription_acknowledgements
            .as_deref()
            .filter(|acks| !acks.is_empty())
        else {
            return Ok(None);
        };
        let scope = DecodeScope::new(&self.budget);
        let mut statuses = scope.vector::<StatusCode>(acks.len())?;
        for ack in acks {
            let status = if !self.subscriptions.contains_key(&ack.subscription_id) {
                StatusCode::BadSubscriptionIdInvalid
            } else {
                let position = self.retransmission_queue.iter().position(|message| {
                    message.subscription_id == ack.subscription_id
                        && message.message.sequence_number == ack.sequence_number
                });
                match position {
                    Some(index) => {
                        self.retransmission_queue.remove(index);
                        StatusCode::Good
                    }
                    None => StatusCode::BadSequenceNumberUnknown,
                }
            };
            statuses.push(status);
        }
        Ok(Some(scope.finish(statuses)))
    }

    /// Construct the actual sequence array in the caller's retained response scope.
    pub(super) fn available_sequence_numbers(
        &self,
        subscription_id: u32,
        scope: &DecodeScope,
    ) -> opcua_types::EncodingResult<Option<Vec<u32>>> {
        let count = self
            .retransmission_queue
            .iter()
            .filter(|value| value.subscription_id == subscription_id)
            .count();
        if count == 0 {
            return Ok(None);
        }
        let mut sequences = scope.vector::<u32>(count)?;
        sequences.extend(
            self.retransmission_queue
                .iter()
                .filter(|value| value.subscription_id == subscription_id)
                .map(|value| value.message.sequence_number),
        );
        Ok(Some(sequences))
    }

    /// Process every prepared recipient; failures are retained in a complete fixed-size outcome.
    pub(super) fn notify_batch(&mut self, entries: &[Delivery<'_>]) -> NotificationOutcome {
        let now = Instant::now();
        let mut tree = None;
        let mut outcome = NotificationOutcome::default();
        for entry in entries {
            let Some(subscription) = self.subscriptions.get_mut(&entry.handle.subscription_id)
            else {
                outcome.missing += 1;
                continue;
            };
            outcome.processed += 1;
            let result = match &entry.payload {
                Payload::Data(value) => subscription.notify_data_value(
                    &entry.handle.monitored_item_id,
                    value.clone(),
                    now,
                ),
                Payload::Event(event) => {
                    let tree = tree.get_or_insert_with(|| self.type_tree_for_user.get_type_tree());
                    subscription.notify_event(&entry.handle.monitored_item_id, *event, tree.get())
                }
            };
            match result {
                Ok(true) => outcome.queued_or_deferred += 1,
                Ok(false) => (),
                Err(error) => {
                    outcome.failed += 1;
                    if outcome.first_error.is_none() {
                        outcome.first_error = Some(error.status());
                    }
                }
            }
        }
        outcome
    }

    /// Borrow the complete persistent identity without detaching its shared allocation owner.
    pub(super) fn persistent_key(&self) -> &PersistentSessionKey {
        &self.key
    }

    /// Get a reference to the session this subscription collection is owned by.
    pub fn session(&self) -> &Arc<RwLock<Session>> {
        &self.session
    }
}

#[cfg(test)]
mod publication_transaction_tests {
    use super::*;
    use crate::{
        authenticator::UserToken,
        identity_token::IdentityToken,
        subscriptions::monitored_item::{
            tests::MonitoredItemFixture, FilterType, SamplingInterval,
        },
        Server, ServerBuilder,
    };
    use opcua_types::{
        AttributeId, ByteString, DataChangeNotification, DataValue, MessageSecurityMode,
        ReadValueId, RepublishRequest, RequestHeader, SubscriptionAcknowledgement, Variant,
    };
    use std::{
        alloc::Layout,
        error::Error as StdError,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };
    use tokio::sync::oneshot;

    struct PublicationFixture {
        /// Actual server authority for request parameter resolution.
        info: Arc<crate::info::ServerInfo>,
        cache: SessionSubscriptions,
        encoding: SharedDecoded<opcua_types::ContextOwned>,
        server: Server,
        directory: PathBuf,
    }

    struct PendingFixture {
        request: PendingPublish,
        receiver: oneshot::Receiver<Decoded<Response>>,
    }

    impl PublicationFixture {
        fn new() -> Result<Self, Box<dyn StdError>> {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
            let directory = std::env::temp_dir().join(format!(
                "ng-native-publication-{}-{stamp}",
                std::process::id()
            ));
            let (server, handle) = ServerBuilder::new_anonymous(
                "publication transaction",
                ng_gateway_runtime::admission::ByteBudget::try_new(
                    ng_gateway_runtime::admission::ByteBudget::control_bytes()
                        .expect("test root layout")
                        .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                        .expect("test quota total"),
                )
                .expect("server fixture root admission"),
            )
            .application_uri("urn:publication-transaction")
            .pki_dir(&directory)
            .create_sample_keypair(false)
            .build()
            .map_err(std::io::Error::other)?;
            let info = Arc::clone(handle.info());
            let encoding = info.initial_encoding_context().snapshot()?;
            let session = Arc::new(RwLock::new(
                Session::create(
                    &info,
                    opcua_types::session::SessionAuthenticationToken::new(
                        &NodeId::new(0, 127),
                        &info.allocation_budget,
                    )
                    .expect("fixture credential uses the original domain"),
                    7,
                    60000,
                    65536,
                    65536,
                    &info.base_endpoint().into(),
                    opcua_crypto::SecurityPolicy::None,
                    IdentityToken::ImplicitAnonymous,
                    None,
                    &ByteString::null(),
                    &"publication transaction".into(),
                    &Default::default(),
                    MessageSecurityMode::None,
                )
                .expect("fixture original domain admits retained Session description"),
            ));
            let tree = Arc::clone(&info.type_tree);
            let cache = SessionSubscriptions::new(
                SubscriptionLimits {
                    max_pending_publish_requests: 2,
                    max_publish_requests_per_subscription: 2,
                    ..Default::default()
                },
                PersistentSessionKey::new(
                    &UserToken::new("anonymous", &info.allocation_budget)?,
                    MessageSecurityMode::None,
                    info.application_uri.as_ref(),
                    &info.allocation_budget,
                )?,
                session,
                tree,
                &info.allocation_budget,
            )?;
            Ok(Self {
                info,
                cache,
                encoding,
                server,
                directory,
            })
        }

        fn stage_subscription(
            &mut self,
            id: u32,
            value: DataValue,
            start: Instant,
        ) -> EncodingResult<()> {
            let budget = self.encoding.allocation_budget();
            let mut subscription = Subscription::new(
                SubscriptionSpecification {
                    id,
                    publishing_enabled: true,
                    publishing_interval: Duration::from_millis(100),
                    lifetime_counter: 100,
                    keep_alive_counter: 2,
                    priority: 1,
                    max_queued_notifications: 1,
                    max_notifications_per_publish: 1,
                },
                budget,
            )?;
            subscription.insert(
                1,
                MonitoredItemFixture {
                    id: 1,
                    item_to_monitor: ReadValueId {
                        attribute_id: AttributeId::Value as u32,
                        ..Default::default()
                    },
                    monitoring_mode: MonitoringMode::Reporting,
                    filter: FilterType::None,
                    sampling_interval: SamplingInterval::Zero,
                    discard_oldest: true,
                    initial_value: Some(value),
                }
                .build(budget, start)?,
            );
            subscription.tick(
                &chrono::Utc::now(),
                start,
                TickReason::ReceivePublishRequest,
                true,
            );
            self.cache.subscriptions.insert(id, subscription);
            Ok(())
        }

        fn pending(
            &self,
            id: u32,
            acks: &[SubscriptionAcknowledgement],
        ) -> EncodingResult<PendingFixture> {
            let scope = DecodeScope::new(self.encoding.allocation_budget());
            let acknowledgements = if acks.is_empty() {
                None
            } else {
                let mut values = scope.vector::<SubscriptionAcknowledgement>(acks.len())?;
                values.extend(acks.iter().map(|ack| SubscriptionAcknowledgement {
                    subscription_id: ack.subscription_id,
                    sequence_number: ack.sequence_number,
                }));
                Some(values)
            };
            scope.reserve_layout(Layout::new::<PublishRequest>())?;
            let request = scope.finish(Box::new(PublishRequest {
                request_header: RequestHeader {
                    request_handle: id,
                    timeout_hint: 60000,
                    ..Default::default()
                },
                subscription_acknowledgements: acknowledgements,
            }));
            let (response, receiver) = oneshot::channel();
            Ok(PendingFixture {
                request: PendingPublish {
                    response,
                    request_id: id,
                    encoding: self.encoding.clone(),
                    request,
                    ack_results: None,
                    deadline: Instant::now() + Duration::from_secs(60),
                },
                receiver,
            })
        }

        fn dispose(self) -> Result<(), Box<dyn StdError>> {
            let Self {
                info,
                cache,
                encoding,
                server,
                directory,
            } = self;
            drop(cache);
            drop(encoding);
            drop(server);
            drop(info);
            if directory.exists() {
                std::fs::remove_dir_all(directory)?;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn publication_wire_refusal_retains_both_owners_then_recovers(
    ) -> Result<(), Box<dyn StdError>> {
        let mut fixture = PublicationFixture::new()?;
        let budget = fixture.encoding.allocation_budget().clone();
        let start = Instant::now() + Duration::from_secs(1);
        let wall = chrono::Utc::now();
        fixture.stage_subscription(
            1,
            DataValue::value_only(Variant::ByteString(ByteString::from(vec![0x5a; 32768]))),
            start,
        )?;
        let PendingFixture {
            request,
            mut receiver,
        } = fixture.pending(1, &[])?;
        fixture.cache.enqueue_publish_request(&wall, start, request);
        let clock = start + Duration::from_millis(100);
        let time = wall + chrono::Duration::milliseconds(100);
        assert_eq!(
            fixture
                .cache
                .subscriptions
                .get_mut(&1)
                .expect("subscription")
                .tick(&time, clock, TickReason::TickTimerFired, true,),
            TickResult::Enqueued
        );
        let original = fixture
            .cache
            .subscriptions
            .get(&1)
            .expect("subscription")
            .next_notification()
            .expect("actual prepared message")
            .clone();
        let occupied = budget
            .reserve(budget.limit() - budget.used_bytes() - 4096)
            .expect("wire-only quota pressure");
        let error = fixture
            .cache
            .prepare_publish(
                fixture.cache.subscriptions.get(&1).expect("subscription"),
                &time,
                clock,
            )
            .err()
            .expect("actual wire admission must refuse");
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        assert!(error
            .to_string()
            .contains("Cannot admit the complete Publish wire body"));
        assert_eq!(fixture.cache.publish_request_queue.len(), 1);
        assert!(fixture.cache.retransmission_queue.is_empty());
        assert!(SharedDecoded::ptr_eq(
            &original,
            fixture
                .cache
                .subscriptions
                .get(&1)
                .expect("subscription")
                .next_notification()
                .expect("retained original message")
        ));
        drop(occupied);
        fixture
            .cache
            .tick(&time, clock, TickReason::ReceivePublishRequest);
        let response = receiver.try_recv()?;
        assert_eq!(response.encoding_error(), None);
        assert_eq!(response.status(), StatusCode::Good);
        assert!(fixture.cache.publish_request_queue.is_empty());
        assert!(fixture
            .cache
            .subscriptions
            .get(&1)
            .expect("subscription")
            .next_notification()
            .is_none());
        assert!(SharedDecoded::ptr_eq(
            &original,
            &fixture
                .cache
                .retransmission_queue
                .front()
                .expect("retransmission owner")
                .message
        ));
        let republished = fixture.cache.republish(&RepublishRequest {
            subscription_id: 1,
            retransmit_sequence_number: 1,
            ..Default::default()
        })?;
        let body = republished
            .notification_message
            .notification_data
            .as_ref()
            .expect("notification body")[0]
            .inner_as::<DataChangeNotification>()
            .expect("typed data-change body");
        let Variant::ByteString(bytes) = body.monitored_items.as_ref().expect("monitored data")[0]
            .value
            .value
            .as_ref()
            .expect("sample")
        else {
            panic!("Expected the original byte string");
        };
        assert_eq!(bytes.as_ref(), &[0x5a; 32768]);
        drop(republished);
        drop(response);
        drop(original);
        fixture.dispose()?;
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[tokio::test]
    async fn acknowledgement_receipt_eviction_and_keepalive_keep_ordered_owners(
    ) -> Result<(), Box<dyn StdError>> {
        let mut fixture = PublicationFixture::new()?;
        let budget = fixture.encoding.allocation_budget().clone();
        let start = Instant::now() + Duration::from_secs(1);
        let wall = chrono::Utc::now();
        fixture.stage_subscription(1, DataValue::value_only(Variant::Int32(1)), start)?;
        for number in 1..=5 {
            let clock = start + Duration::from_millis(u64::from(number) * 100);
            let time = wall + chrono::Duration::milliseconds(i64::from(number) * 100);
            if number > 1 {
                fixture
                    .cache
                    .subscriptions
                    .get_mut(&1)
                    .expect("subscription")
                    .notify_data_value(
                        &1,
                        SharedDecoded::build(DecodeScope::new(&budget), |_| {
                            Ok(DataValue::value_only(Variant::Int32(number as i32)))
                        })?,
                        clock - Duration::from_millis(50),
                    )?;
            }
            let PendingFixture {
                request,
                mut receiver,
            } = fixture.pending(number, &[])?;
            fixture.cache.enqueue_publish_request(&time, clock, request);
            fixture.cache.tick(&time, clock, TickReason::TickTimerFired);
            assert_eq!(receiver.try_recv()?.status(), StatusCode::Good);
        }
        {
            let scope = DecodeScope::new(&budget);
            assert_eq!(
                fixture
                    .cache
                    .available_sequence_numbers(1, &scope)?
                    .as_deref(),
                Some([2, 3, 4, 5].as_slice())
            );
        }
        let acks = [
            SubscriptionAcknowledgement {
                subscription_id: 1,
                sequence_number: 2,
            },
            SubscriptionAcknowledgement {
                subscription_id: 1,
                sequence_number: 2,
            },
            SubscriptionAcknowledgement {
                subscription_id: 1,
                sequence_number: 99,
            },
            SubscriptionAcknowledgement {
                subscription_id: 999,
                sequence_number: 1,
            },
        ];
        let PendingFixture {
            request,
            mut receiver,
        } = fixture.pending(6, &acks)?;
        fixture
            .cache
            .enqueue_publish_request(&wall, start + Duration::from_millis(550), request);
        assert_eq!(
            fixture
                .cache
                .publish_request_queue
                .front()
                .expect("pending ACK results")
                .ack_results
                .as_ref()
                .expect("guarded ACK results")
                .as_slice(),
            [
                StatusCode::Good,
                StatusCode::BadSequenceNumberUnknown,
                StatusCode::BadSequenceNumberUnknown,
                StatusCode::BadSubscriptionIdInvalid
            ]
        );
        {
            let scope = DecodeScope::new(&budget);
            assert_eq!(
                fixture
                    .cache
                    .available_sequence_numbers(1, &scope)?
                    .as_deref(),
                Some([3, 4, 5].as_slice())
            );
        }
        for millis in [600, 700] {
            fixture.cache.tick(
                &(wall + chrono::Duration::milliseconds(millis)),
                start + Duration::from_millis(millis as u64),
                TickReason::TickTimerFired,
            );
        }
        let clock = start + Duration::from_millis(800);
        let time = wall + chrono::Duration::milliseconds(800);
        fixture
            .cache
            .subscriptions
            .get_mut(&1)
            .expect("subscription")
            .tick(&time, clock, TickReason::TickTimerFired, true);
        let control = fixture
            .cache
            .subscriptions
            .get(&1)
            .expect("subscription")
            .next_notification()
            .expect("keepalive");
        assert_eq!(control.sequence_number, 6);
        assert!(control.notification_data.as_ref().is_none_or(Vec::is_empty));
        fixture
            .cache
            .tick(&time, clock, TickReason::ReceivePublishRequest);
        let response = receiver.try_recv()?;
        assert_eq!(response.encoding_error(), None);
        assert_eq!(fixture.cache.retransmission_queue.len(), 3);
        assert!(matches!(
            fixture.cache.find_notification_message(1, 6),
            Err(StatusCode::BadMessageNotAvailable)
        ));
        drop(response);
        fixture.dispose()?;
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    impl PublicationFixture {
        /// Exercise the actual constructor and cache response after a backend accepts the item.
        fn stage_requested_sampling(
            &mut self,
            interval: f64,
            backend_minimum: Option<f64>,
        ) -> Result<Decoded<Vec<opcua_types::MonitoredItemCreateResult>>, Box<dyn StdError>>
        {
            let publishing_interval = self
                .cache
                .get(11)
                .ok_or("subscription missing")?
                .publishing_interval();
            let tree = self.info.type_tree.read();
            let mut item = CreateMonitoredItem::new(
                opcua_types::MonitoredItemCreateRequest {
                    item_to_monitor: ReadValueId {
                        node_id: opcua_types::VariableId::ServerServiceLevel.into(),
                        attribute_id: AttributeId::Value as u32,
                        ..Default::default()
                    },
                    monitoring_mode: MonitoringMode::Reporting,
                    requested_parameters: opcua_types::MonitoringParameters {
                        sampling_interval: interval,
                        queue_size: 4,
                        discard_oldest: true,
                        ..Default::default()
                    },
                },
                MonitoredItemHandle {
                    subscription_id: 11,
                    monitored_item_id: 2,
                },
                &self.info,
                crate::subscriptions::MonitoredItemTiming {
                    timestamps_to_return: TimestampsToReturn::Both,
                    publishing_interval,
                },
                &*tree,
                None,
                self.encoding.clone(),
            )?;
            if let Some(minimum) = backend_minimum {
                item.revise_sampling_interval(minimum)?;
            }
            item.set_status(StatusCode::Good);
            Ok(self.cache.create_monitored_items(11, &[item])?)
        }

        /// Change the real subscription through its protocol request handler.
        fn change_publishing(&mut self, millis: f64) -> Result<(), Box<dyn StdError>> {
            let response = self.cache.modify_subscription(
                &opcua_types::ModifySubscriptionRequest {
                    subscription_id: 11,
                    requested_publishing_interval: millis,
                    requested_lifetime_count: 100,
                    requested_max_keep_alive_count: 2,
                    ..Default::default()
                },
                &self.info,
            )?;
            assert_eq!(response.revised_publishing_interval, millis);
            Ok(())
        }
    }

    /// A negative request captures the creation publishing period and keeps sampling after its change.
    #[tokio::test]
    async fn negative_sampling_reply_and_source_cadence_freeze_creation_period(
    ) -> Result<(), Box<dyn StdError>> {
        let mut fixture = PublicationFixture::new()?;
        let budget = fixture.encoding.allocation_budget().clone();
        let start = Instant::now();
        fixture.stage_subscription(11, DataValue::value_only(Variant::Int32(10)), start)?;
        let response = fixture.stage_requested_sampling(-1.0, None)?;
        assert_eq!(response[0].status_code, StatusCode::Good);
        assert_eq!(
            response[0].revised_sampling_interval, 100.0,
            "negative sampling must report the actual captured publishing period"
        );
        drop(response);
        fixture.change_publishing(1000.0)?;
        let start = Instant::now() + Duration::from_secs(10);
        let subscription = fixture.cache.get_mut(11).ok_or("subscription missing")?;
        assert_eq!(
            subscription
                .get(&2)
                .ok_or("item missing")?
                .sampling_interval(),
            100.0
        );
        for (millis, value) in [(0, 0), (50, 1), (150, 2)] {
            subscription.notify_data_value(
                &2,
                SharedDecoded::build(DecodeScope::new(&budget), |_| {
                    Ok(DataValue::value_only(Variant::Int32(value)))
                })?,
                start + Duration::from_millis(millis),
            )?;
        }
        assert_eq!(
            subscription
                .get(&2)
                .ok_or("item missing")?
                .notification_count(),
            3,
            "captured100ms sampling cannot wait for the new1000ms publishing timer"
        );
        fixture.dispose()?;
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Explicit item modification may adopt a new publishing period exactly once.
    #[tokio::test]
    async fn negative_sampling_modify_captures_new_period_without_later_following(
    ) -> Result<(), Box<dyn StdError>> {
        let mut fixture = PublicationFixture::new()?;
        let budget = fixture.encoding.allocation_budget().clone();
        fixture.stage_subscription(
            11,
            DataValue::value_only(Variant::Int32(10)),
            Instant::now(),
        )?;
        drop(fixture.stage_requested_sampling(200.0, None)?);
        fixture.change_publishing(1000.0)?;
        let tree = fixture.info.type_tree.read();
        let updates = fixture.cache.modify_monitored_items(
            11,
            &fixture.info,
            TimestampsToReturn::Both,
            vec![opcua_types::MonitoredItemModifyRequest {
                monitored_item_id: 2,
                requested_parameters: opcua_types::MonitoringParameters {
                    sampling_interval: -1.0,
                    queue_size: 4,
                    discard_oldest: true,
                    ..Default::default()
                },
            }],
            &*tree,
        )?;
        assert_eq!(updates[0].status_code(), StatusCode::Good);
        assert_eq!(
            updates[0].update().revised_sampling_interval,
            1000.0,
            "negative modify must resolve to the current publishing period"
        );
        drop(updates);
        drop(tree);
        fixture.change_publishing(2000.0)?;
        assert_eq!(
            fixture
                .cache
                .get(11)
                .ok_or("subscription missing")?
                .get(&2)
                .ok_or("item missing")?
                .sampling_interval(),
            1000.0
        );
        fixture.dispose()?;
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Backend revision must raise the real interval, retaining fractional milliseconds.
    #[tokio::test]
    async fn backend_sampling_revision_raises_wire_and_registered_period(
    ) -> Result<(), Box<dyn StdError>> {
        let mut fixture = PublicationFixture::new()?;
        let budget = fixture.encoding.allocation_budget().clone();
        fixture.stage_subscription(
            11,
            DataValue::value_only(Variant::Int32(10)),
            Instant::now(),
        )?;
        let response = fixture.stage_requested_sampling(100.0, Some(250.25))?;
        assert_eq!(response[0].status_code, StatusCode::Good);
        assert!(
            (response[0].revised_sampling_interval - 250.25).abs() < 1e-9,
            "backend minimum must raise the returned interval"
        );
        drop(response);
        assert!(
            (fixture
                .cache
                .get(11)
                .ok_or("subscription missing")?
                .get(&2)
                .ok_or("item missing")?
                .sampling_interval()
                - 250.25)
                .abs()
                < 1e-9
        );
        let tree = fixture.info.type_tree.read();
        let updates = fixture.cache.modify_monitored_items(
            11,
            &fixture.info,
            TimestampsToReturn::Both,
            vec![opcua_types::MonitoredItemModifyRequest {
                monitored_item_id: 2,
                requested_parameters: opcua_types::MonitoringParameters {
                    sampling_interval: 1.0,
                    queue_size: 4,
                    discard_oldest: true,
                    ..Default::default()
                },
            }],
            &*tree,
        )?;
        assert_eq!(updates[0].status_code(), StatusCode::Good);
        assert!(
            (updates[0].update().revised_sampling_interval - 250.25).abs() < 1e-9,
            "modification cannot bypass the registered backend floor"
        );
        drop(updates);
        drop(tree);
        fixture.dispose()?;
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Sampling deadlines must run even when no publishing interval expires on that timer tick.
    #[tokio::test]
    async fn pending_sampling_deadline_precedes_independent_publishing_period(
    ) -> Result<(), Box<dyn StdError>> {
        let mut fixture = PublicationFixture::new()?;
        let budget = fixture.encoding.allocation_budget().clone();
        let start = Instant::now();
        fixture.stage_subscription(11, DataValue::value_only(Variant::Int32(10)), start)?;
        drop(fixture.stage_requested_sampling(100.0, None)?);
        fixture.change_publishing(1000.0)?;
        let start = Instant::now() + Duration::from_secs(10);
        let subscription = fixture.cache.get_mut(11).ok_or("subscription missing")?;
        subscription.tick(
            &chrono::Utc::now(),
            start,
            TickReason::TickTimerFired,
            false,
        );
        for (millis, value) in [(0, 0), (50, 1)] {
            subscription.notify_data_value(
                &2,
                SharedDecoded::build(DecodeScope::new(&budget), |_| {
                    Ok(DataValue::value_only(Variant::Int32(value)))
                })?,
                start + Duration::from_millis(millis),
            )?;
        }
        assert_eq!(
            subscription
                .get(&2)
                .ok_or("item missing")?
                .notification_count(),
            2
        );
        subscription.tick(
            &chrono::Utc::now(),
            start + Duration::from_millis(100),
            TickReason::TickTimerFired,
            false,
        );
        assert_eq!(
            subscription
                .get(&2)
                .ok_or("item missing")?
                .notification_count(),
            3,
            "a due deferred source cannot wait for an unrelated publishing deadline"
        );
        fixture.dispose()?;
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A backend status update cannot turn rejected timing into a successful zero-period item.
    #[tokio::test]
    async fn invalid_sampling_parameters_cannot_be_erased_by_backend_acceptance(
    ) -> Result<(), Box<dyn StdError>> {
        for interval in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut fixture = PublicationFixture::new()?;
            let budget = fixture.encoding.allocation_budget().clone();
            fixture.stage_subscription(
                11,
                DataValue::value_only(Variant::Int32(10)),
                Instant::now(),
            )?;
            let response = fixture.stage_requested_sampling(interval, None)?;
            assert_eq!(response[0].status_code, StatusCode::BadOutOfRange);
            assert!(fixture
                .cache
                .get(11)
                .ok_or("subscription missing")?
                .get(&2)
                .is_none());
            drop(response);
            fixture.dispose()?;
            assert_eq!(
                budget.used_bytes(),
                ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }
}
