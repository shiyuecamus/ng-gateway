use opcua_nodes::events::event::Event;
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::handle::Handle;
use opcua_nodes::TypeTree;
use opcua_types::{
    admission::{
        buffer::{AdmittedRing, StagedVec},
        shared::SharedDecoded,
        DecodeScope,
    },
    extension_object::{body::ExtensionBody, ExtensionObject},
    DataChangeNotification, DataValue, DateTime, DateTimeUtc, EncodingResult, Error,
    EventFieldList, EventNotificationList, MonitoredItemNotification, NotificationMessage,
    StatusChangeNotification, StatusCode,
};
use tracing::trace;

use super::monitored_item::{MonitoredItem, Notification};

#[derive(Debug, Copy, Clone, PartialEq)]
/// Current internal state of the subscription.
pub enum SubscriptionState {
    /// The subscription has been closed and will be removed soon.
    Closed,
    /// The subscription is being created.
    Creating,
    /// The subscription is operating normally.
    Normal,
    /// The subscription is waiting for publish requests that are
    /// not arriving as expected.
    Late,
    /// The subscription is sending keep alives because no
    /// data is being produced.
    KeepAlive,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
/// Unique identifier for a monitored item on the server.
pub struct MonitoredItemHandle {
    /// Subscription this monitored item belongs to.
    pub subscription_id: u32,
    /// ID of this monitored item.
    pub monitored_item_id: u32,
}

#[derive(Debug)]
pub(crate) struct SubscriptionStateParams {
    pub notifications_available: bool,
    pub more_notifications: bool,
    pub publishing_req_queued: bool,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum UpdateStateAction {
    None,
    // Return a keep alive
    ReturnKeepAlive,
    // Return notifications
    ReturnNotifications,
    // The subscription was created normally
    SubscriptionCreated,
    // The subscription has expired and must be closed
    SubscriptionExpired,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum TickResult {
    Expired,
    Enqueued,
    None,
    AdmissionFailed(StatusCode),
}

/// This is for debugging purposes. It allows the caller to validate the output state if required.
///
/// Values correspond to state table in OPC UA Part 4 5.13.1.2
///
#[derive(Debug, Copy, Clone, PartialEq)]
pub(crate) enum HandledState {
    None0 = 0,
    Create3 = 3,
    Normal4 = 4,
    Normal5 = 5,
    IntervalElapsed6 = 6,
    IntervalElapsed7 = 7,
    IntervalElapsed8 = 8,
    IntervalElapsed9 = 9,
    Late10 = 10,
    Late11 = 11,
    Late12 = 12,
    KeepAlive13 = 13,
    KeepAlive14 = 14,
    KeepAlive15 = 15,
    KeepAlive16 = 16,
    KeepAlive17 = 17,
    Closed27 = 27,
}

#[derive(Debug)]
/// A single subscription maintained by the server.
pub struct Subscription {
    id: u32,
    publishing_interval: Duration,
    max_lifetime_counter: u32,
    max_keep_alive_counter: u32,
    priority: u8,
    monitored_items: HashMap<u32, MonitoredItem>,
    /// Monitored items that have seen notifications.
    notified_monitored_items: HashSet<u32>,
    /// State of the subscription
    state: SubscriptionState,
    /// A value that contains the number of consecutive publishing timer expirations without Client
    /// activity before the Subscription is terminated.
    lifetime_counter: u32,
    /// Keep alive counter decrements when there are no notifications to publish and when it expires
    /// requests to send an empty notification as a keep alive event
    keep_alive_counter: u32,
    /// boolean value that is set to true to mean that either a NotificationMessage or a keep-alive
    /// Message has been sent on the Subscription. It is a flag that is used to ensure that either
    /// a NotificationMessage or a keep-alive Message is sent out the first time the publishing timer
    /// expires.
    first_message_sent: bool,
    /// The parameter that requests publishing to be enabled or disabled.
    publishing_enabled: bool,
    /// A flag that tells the subscription to send the latest value of every monitored item on the
    /// next publish request.
    resend_data: bool,
    /// The next sequence number to be sent
    sequence_number: Handle,
    // The time that the subscription interval last fired
    last_time_publishing_interval_elapsed: Instant,
    // Currently outstanding notifications to send
    notifications: AdmittedRing<SharedDecoded<NotificationMessage>>,
    control_notification: Option<SharedDecoded<NotificationMessage>>,
    publication_backlog: bool,
    budget: ByteBudget,
    resend_cursor: Option<u32>,
    /// Maximum number of queued notifications.
    max_queued_notifications: usize,
    /// Maximum number of notifications per publish.
    max_notifications_per_publish: usize,
}

#[derive(Debug, Copy, Clone, PartialEq)]
pub(crate) enum TickReason {
    ReceivePublishRequest,
    TickTimerFired,
}

/// Complete admission inputs for a real subscription runtime.
pub(super) struct SubscriptionSpecification {
    pub id: u32,
    pub publishing_enabled: bool,
    pub publishing_interval: Duration,
    pub lifetime_counter: u32,
    pub keep_alive_counter: u32,
    pub priority: u8,
    pub max_queued_notifications: usize,
    pub max_notifications_per_publish: u64,
}

struct PreparedDrain {
    id: u32,
    count: usize,
    limit: usize,
    released: Option<usize>,
}

impl Subscription {
    pub(super) fn new(
        spec: SubscriptionSpecification,
        budget: &ByteBudget,
    ) -> EncodingResult<Self> {
        if spec.publishing_interval.is_zero()
            || Instant::now()
                .checked_add(spec.publishing_interval)
                .is_none()
        {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "Invalid subscription timing or message capacity",
            ));
        }
        let count_limit = if spec.max_queued_notifications == 0 {
            budget.limit()
                / std::mem::size_of::<Option<SharedDecoded<NotificationMessage>>>().max(1)
        } else {
            spec.max_queued_notifications
        };
        let notifications = AdmittedRing::new(
            &DecodeScope::new(budget),
            spec.max_queued_notifications,
            count_limit,
        )?;
        let max_notifications_per_publish = usize::try_from(spec.max_notifications_per_publish)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfRange,
                    "Notification count exceeds native size",
                )
            })?;
        Ok(Self {
            id: spec.id,
            publishing_interval: spec.publishing_interval,
            max_lifetime_counter: spec.lifetime_counter,
            max_keep_alive_counter: spec.keep_alive_counter,
            priority: spec.priority,
            monitored_items: HashMap::new(),
            notified_monitored_items: HashSet::new(),
            state: SubscriptionState::Creating,
            lifetime_counter: spec.lifetime_counter,
            keep_alive_counter: spec.keep_alive_counter,
            first_message_sent: false,
            resend_data: false,
            publishing_enabled: spec.publishing_enabled,
            sequence_number: Handle::new(1),
            last_time_publishing_interval_elapsed: Instant::now(),
            notifications,
            control_notification: None,
            publication_backlog: false,
            max_queued_notifications: spec.max_queued_notifications,
            max_notifications_per_publish,
            budget: budget.clone(),
            resend_cursor: None,
        })
    }

    /// Get the number of monitored items in this subscription.
    pub fn len(&self) -> usize {
        self.monitored_items.len()
    }

    /// Return whether the subscription has no monitored items.
    pub fn is_empty(&self) -> bool {
        self.monitored_items.is_empty()
    }

    pub(super) fn get_mut(&mut self, id: &u32) -> Option<&mut MonitoredItem> {
        self.monitored_items.get_mut(id)
    }

    /// Get a reference to a monitored item managed by this subscription.
    pub fn get(&self, id: &u32) -> Option<&MonitoredItem> {
        self.monitored_items.get(id)
    }

    /// Return whether the subscription contains the given monitored item ID.
    pub fn contains_key(&self, id: &u32) -> bool {
        self.monitored_items.contains_key(id)
    }

    /// Iterate over the monitored items in the subscription.
    pub fn items(&self) -> impl Iterator<Item = &MonitoredItem> {
        self.monitored_items.values()
    }

    pub(super) fn drain(&mut self) -> impl Iterator<Item = (u32, MonitoredItem)> + '_ {
        self.monitored_items.drain()
    }

    /// Set `resend_data`. The next publish request will send values for all
    /// monitored items, whether or not they have produced any new data.
    pub fn set_resend_data(&mut self) {
        self.resend_data = true;
        self.resend_cursor = None;
    }

    pub(super) fn remove(&mut self, id: &u32) -> Option<MonitoredItem> {
        let removed = self.monitored_items.remove(id);
        if removed.is_some() {
            self.notified_monitored_items.remove(id);
            for item in self.monitored_items.values_mut() {
                item.set_triggering(&[], std::slice::from_ref(id));
            }
        }
        removed
    }

    /// Prepare both actual runtime indexes before publishing a staged monitored-item batch.
    pub(super) fn reserve_monitored(&mut self, additional: usize) -> Result<(), StatusCode> {
        self.monitored_items
            .try_reserve(additional)
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        self.notified_monitored_items
            .try_reserve(additional)
            .map_err(|_| StatusCode::BadOutOfMemory)
    }

    pub(super) fn insert(&mut self, id: u32, item: MonitoredItem) {
        self.monitored_items.insert(id, item);
        self.notified_monitored_items.insert(id);
    }

    /// Notify the given monitored item of a new data value.
    pub fn notify_data_value(
        &mut self,
        id: &u32,
        value: SharedDecoded<DataValue>,
        now: Instant,
    ) -> EncodingResult<bool> {
        let Some(item) = self.monitored_items.get_mut(id) else {
            return Ok(false);
        };
        let changed = item.notify_data_value(value, now)?;
        if changed || item.has_pending_work() {
            self.notified_monitored_items.insert(*id);
        }
        Ok(changed)
    }

    /// Evaluate and queue an actual event while retaining any resource failure for future work.
    pub fn notify_event(
        &mut self,
        id: &u32,
        event: &dyn Event,
        tree: &dyn TypeTree,
    ) -> EncodingResult<bool> {
        let Some(item) = self.monitored_items.get_mut(id) else {
            return Ok(false);
        };
        let result = item.notify_event(event, tree);
        if result.as_ref().is_ok_and(|changed| *changed) || item.has_pending_work() {
            self.notified_monitored_items.insert(*id);
        }
        result
    }

    /// Tests if the publishing interval has elapsed since the last time this function in which case
    /// it returns `true` and updates its internal state.
    fn test_and_set_publishing_interval_elapsed(&mut self, now: Instant) -> bool {
        // Look at the last expiration time compared to now and see if it matches
        // or exceeds the publishing interval
        let elapsed = now - self.last_time_publishing_interval_elapsed;
        if elapsed >= self.publishing_interval {
            self.last_time_publishing_interval_elapsed = now;
            true
        } else {
            false
        }
    }

    fn get_state_transition(
        &self,
        tick_reason: TickReason,
        p: SubscriptionStateParams,
    ) -> HandledState {
        // The full state transition table from Part 4 5.13.1.
        // Note that the exact layout here is written to be as close as possible to the state transition
        // table. Avoid changing it to clean it up or remove redundant checks. To make it easier to debug,
        // it should be as one-to-one with the original document as possible.
        #[allow(clippy::nonminimal_bool)]
        match (self.state, tick_reason) {
            // Expiry is a distinct event; an ordinary timer transition cannot mask it.
            (
                SubscriptionState::Normal | SubscriptionState::Late | SubscriptionState::KeepAlive,
                TickReason::TickTimerFired,
            ) if !p.publishing_req_queued && self.lifetime_counter <= 1 => HandledState::Closed27,
            (SubscriptionState::Creating, _) => HandledState::Create3,
            (SubscriptionState::Normal, TickReason::ReceivePublishRequest)
                if !self.publishing_enabled || self.publishing_enabled && !p.more_notifications =>
            {
                HandledState::Normal4
            }
            (SubscriptionState::Normal, TickReason::ReceivePublishRequest)
                if self.publishing_enabled && p.more_notifications =>
            {
                HandledState::Normal5
            }
            (SubscriptionState::Normal, TickReason::TickTimerFired)
                if p.publishing_req_queued
                    && self.publishing_enabled
                    && p.notifications_available =>
            {
                HandledState::IntervalElapsed6
            }
            (SubscriptionState::Normal, TickReason::TickTimerFired)
                if p.publishing_req_queued
                    && !self.first_message_sent
                    && (!self.publishing_enabled
                        || self.publishing_enabled && !p.notifications_available) =>
            {
                HandledState::IntervalElapsed7
            }
            (SubscriptionState::Normal, TickReason::TickTimerFired)
                if !p.publishing_req_queued
                    && (!self.first_message_sent
                        || self.publishing_enabled && p.notifications_available) =>
            {
                HandledState::IntervalElapsed8
            }
            (SubscriptionState::Normal, TickReason::TickTimerFired)
                if self.first_message_sent
                    && (!self.publishing_enabled
                        || self.publishing_enabled && !p.notifications_available) =>
            {
                HandledState::IntervalElapsed9
            }
            (SubscriptionState::Late, TickReason::ReceivePublishRequest)
                if self.publishing_enabled
                    && (p.notifications_available || p.more_notifications) =>
            {
                HandledState::Late10
            }
            (SubscriptionState::Late, TickReason::ReceivePublishRequest)
                if !self.publishing_enabled
                    || self.publishing_enabled
                        && !p.notifications_available
                        && !p.more_notifications =>
            {
                HandledState::Late11
            }
            // This check is not in the spec, but without it the lifetime counter won't behave properly.
            // This is probably an error in the standard.
            (SubscriptionState::Late, TickReason::TickTimerFired) if self.lifetime_counter > 1 => {
                HandledState::Late12
            }
            (SubscriptionState::KeepAlive, TickReason::ReceivePublishRequest) => {
                HandledState::KeepAlive13
            }
            (SubscriptionState::KeepAlive, TickReason::TickTimerFired)
                if self.publishing_enabled
                    && p.notifications_available
                    && p.publishing_req_queued =>
            {
                HandledState::KeepAlive14
            }
            (SubscriptionState::KeepAlive, TickReason::TickTimerFired)
                if p.publishing_req_queued
                    && self.keep_alive_counter == 1
                    && (!self.publishing_enabled
                        || self.publishing_enabled && !p.notifications_available) =>
            {
                HandledState::KeepAlive15
            }
            (SubscriptionState::KeepAlive, TickReason::TickTimerFired)
                if self.keep_alive_counter > 1
                    && (!self.publishing_enabled
                        || self.publishing_enabled && !p.notifications_available) =>
            {
                HandledState::KeepAlive16
            }
            (SubscriptionState::KeepAlive, TickReason::TickTimerFired)
                if !p.publishing_req_queued
                    && (self.keep_alive_counter == 1
                        || self.keep_alive_counter > 1
                            && self.publishing_enabled
                            && p.notifications_available) =>
            {
                HandledState::KeepAlive17
            }
            _ => HandledState::None0,
        }
    }

    fn handle_state_transition(&mut self, transition: HandledState) -> UpdateStateAction {
        match transition {
            HandledState::None0 => UpdateStateAction::None,
            HandledState::Create3 => {
                self.state = SubscriptionState::Normal;
                self.first_message_sent = false;
                UpdateStateAction::SubscriptionCreated
            }
            HandledState::Normal4 => {
                // Publish req queued at session level.
                UpdateStateAction::None
            }
            HandledState::Normal5 => {
                self.first_message_sent = true;
                self.reset_lifetime_counter();
                UpdateStateAction::ReturnNotifications
            }
            HandledState::IntervalElapsed6 => {
                self.reset_lifetime_counter();
                self.start_publishing_timer();
                self.first_message_sent = true;
                UpdateStateAction::ReturnNotifications
            }
            HandledState::IntervalElapsed7 => {
                self.reset_lifetime_counter();
                self.start_publishing_timer();
                self.first_message_sent = true;
                UpdateStateAction::ReturnKeepAlive
            }
            HandledState::IntervalElapsed8 => {
                self.start_publishing_timer();
                self.state = SubscriptionState::Late;
                UpdateStateAction::None
            }
            HandledState::IntervalElapsed9 => {
                self.start_publishing_timer();
                self.reset_keep_alive_counter();
                self.state = SubscriptionState::KeepAlive;
                UpdateStateAction::None
            }
            HandledState::Late10 => {
                self.reset_lifetime_counter();
                self.first_message_sent = true;
                self.state = SubscriptionState::Normal;
                UpdateStateAction::ReturnNotifications
            }
            HandledState::Late11 => {
                self.reset_lifetime_counter();
                self.first_message_sent = true;
                self.state = SubscriptionState::KeepAlive;
                UpdateStateAction::ReturnKeepAlive
            }
            HandledState::Late12 => {
                self.start_publishing_timer();
                self.state = SubscriptionState::Late;
                UpdateStateAction::None
            }
            HandledState::KeepAlive13 => {
                // No-op, publish req enqueued at session level.
                UpdateStateAction::None
            }
            HandledState::KeepAlive14 => {
                self.reset_lifetime_counter();
                self.start_publishing_timer();
                self.first_message_sent = true;
                self.state = SubscriptionState::Normal;
                UpdateStateAction::ReturnNotifications
            }
            HandledState::KeepAlive15 => {
                self.start_publishing_timer();
                self.reset_keep_alive_counter();
                UpdateStateAction::ReturnKeepAlive
            }
            HandledState::KeepAlive16 => {
                self.start_publishing_timer();
                self.keep_alive_counter -= 1;
                UpdateStateAction::None
            }
            HandledState::KeepAlive17 => {
                self.start_publishing_timer();
                self.state = SubscriptionState::Late;
                UpdateStateAction::None
            }
            HandledState::Closed27 => {
                self.state = SubscriptionState::Closed;
                UpdateStateAction::SubscriptionExpired
            }
        }
    }

    fn notifications_available(&self, resend_data: bool) -> bool {
        if !self.notifications.is_empty() {
            return true;
        }
        self.monitored_items.iter().any(|(id, item)| {
            item.reportable_count() > 0
                || resend_data
                    && item.is_reporting()
                    && item.has_last_value()
                    && self.resend_cursor.is_none_or(|cursor| *id > cursor)
                || item.is_sampling()
                    && item.pending_trigger_targets().any(|target| {
                        self.monitored_items.get(&target).is_some_and(|target| {
                            target.is_sampling() && target.has_notifications()
                        })
                    })
        })
    }

    pub(super) fn tick(
        &mut self,
        now: &DateTimeUtc,
        now_instant: Instant,
        tick_reason: TickReason,
        publishing_req_queued: bool,
    ) -> TickResult {
        let before = (
            self.state,
            self.lifetime_counter,
            self.keep_alive_counter,
            self.first_message_sent,
            self.last_time_publishing_interval_elapsed,
            self.resend_data,
            self.resend_cursor,
            self.publication_backlog,
        );
        let publishing_interval_elapsed = match tick_reason {
            TickReason::ReceivePublishRequest => false,
            TickReason::TickTimerFired => {
                if self.state == SubscriptionState::Creating {
                    true
                } else {
                    self.test_and_set_publishing_interval_elapsed(now_instant)
                }
            }
        };

        // Sampling deadlines are independent of publication cadence, including after a modify.
        for item in self.monitored_items.values_mut() {
            if let Err(error) = item.sample_pending(now_instant) {
                self.last_time_publishing_interval_elapsed = before.4;
                return TickResult::AdmissionFailed(error.status());
            }
        }
        if matches!(tick_reason, TickReason::TickTimerFired) && !publishing_interval_elapsed {
            return TickResult::None;
        }
        // First, get the actual state transition we're in.
        let transition = self.get_state_transition(
            tick_reason,
            SubscriptionStateParams {
                notifications_available: self.notifications_available(self.resend_data),
                more_notifications: self.more_notifications(),
                publishing_req_queued,
            },
        );
        let action = self.handle_state_transition(transition);

        let result = (|| -> EncodingResult<TickResult> {
            match action {
                UpdateStateAction::None | UpdateStateAction::SubscriptionCreated => {
                    Ok(TickResult::None)
                }
                UpdateStateAction::ReturnKeepAlive => {
                    if self.control_notification.is_none() {
                        let sequence = self.notifications.front().map_or_else(
                            || self.sequence_number.peek_next(),
                            |message| message.sequence_number,
                        );
                        let notification =
                            SharedDecoded::build(DecodeScope::new(&self.budget), |_| {
                                Ok(NotificationMessage::keep_alive(
                                    sequence,
                                    DateTime::from(*now),
                                ))
                            })?;
                        self.set_control_notification(notification)?;
                    }
                    Ok(TickResult::Enqueued)
                }
                UpdateStateAction::ReturnNotifications => {
                    if self.notifications.is_empty() {
                        self.tick_monitored_items(now)?;
                    }
                    Ok(if self.notifications.is_empty() {
                        TickResult::None
                    } else {
                        TickResult::Enqueued
                    })
                }
                UpdateStateAction::SubscriptionExpired => {
                    let notification = self.status_message(
                        self.sequence_number.peek_next(),
                        now,
                        StatusCode::BadTimeout,
                    )?;
                    self.set_control_notification(notification)?;
                    while self.notifications.pop_front().is_some() {}
                    self.publication_backlog = false;
                    self.sequence_number.next();
                    // The session drains actual monitored owners and invokes their cleanup callbacks.
                    Ok(TickResult::Expired)
                }
            }
        })();
        match result {
            Ok(result) => result,
            Err(error) => {
                (
                    self.state,
                    self.lifetime_counter,
                    self.keep_alive_counter,
                    self.first_message_sent,
                    self.last_time_publishing_interval_elapsed,
                    self.resend_data,
                    self.resend_cursor,
                    self.publication_backlog,
                ) = before;
                TickResult::AdmissionFailed(error.status())
            }
        }
    }

    fn set_control_notification(
        &mut self,
        notification: SharedDecoded<NotificationMessage>,
    ) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            notification.allocation_budget(),
            &self.budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Subscription message belongs to another byte domain",
            ));
        }
        self.control_notification = Some(notification);
        Ok(())
    }

    pub(super) fn next_notification(&self) -> Option<&SharedDecoded<NotificationMessage>> {
        self.control_notification.as_ref().or_else(|| {
            self.publishing_enabled
                .then(|| self.notifications.front())
                .flatten()
        })
    }

    pub(super) fn take_notification(&mut self) -> Option<SharedDecoded<NotificationMessage>> {
        self.control_notification.take().or_else(|| {
            self.publishing_enabled
                .then(|| self.notifications.pop_front())
                .flatten()
        })
    }

    pub(super) fn restore_notification(
        &mut self,
        notification: SharedDecoded<NotificationMessage>,
    ) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            notification.allocation_budget(),
            &self.budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Cannot restore a foreign notification owner",
            ));
        }
        let control = notification
            .notification_data
            .as_ref()
            .is_none_or(Vec::is_empty)
            || notification
                .notification_data
                .as_deref()
                .is_some_and(|bodies| {
                    bodies
                        .iter()
                        .any(|body| body.inner_as::<StatusChangeNotification>().is_some())
                });
        if control && self.control_notification.is_none() {
            self.control_notification = Some(notification);
            Ok(())
        } else {
            self.notifications.push_front(notification).map_err(|_| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Cannot restore a prepared subscription notification",
                )
            })
        }
    }

    pub(super) fn more_notifications(&self) -> bool {
        self.control_notification.is_some()
            || self.publishing_enabled
                && (!self.notifications.is_empty() || self.publication_backlog)
    }

    pub(super) fn notifications_after_front(&self) -> bool {
        self.publishing_enabled
            && (self.publication_backlog
                || self.notifications.len() > usize::from(self.control_notification.is_none()))
    }

    pub(super) fn ready_to_remove(&self) -> bool {
        self.state == SubscriptionState::Closed
            && self.control_notification.is_none()
            && self.notifications.is_empty()
    }

    /// Build actual standard notification bodies while transferring every prepared field owner.
    fn make_notification_message(
        budget: &ByteBudget,
        sequence: u32,
        notifications: StagedVec<Notification>,
        now: &DateTimeUtc,
    ) -> EncodingResult<SharedDecoded<NotificationMessage>> {
        let data_count = notifications
            .as_slice()
            .iter()
            .filter(|value| matches!(value, Notification::MonitoredItemNotification(_)))
            .count();
        let event_count = notifications.as_slice().len() - data_count;
        let mut data = if data_count == 0 {
            None
        } else {
            let scope = DecodeScope::new(budget);
            scope.reserve_array::<DataChangeNotification>(1)?;
            let values = scope.vector::<MonitoredItemNotification>(data_count)?;
            Some(scope.finish(DataChangeNotification {
                monitored_items: Some(values),
                diagnostic_infos: None,
            }))
        };
        let mut events = if event_count == 0 {
            None
        } else {
            let scope = DecodeScope::new(budget);
            scope.reserve_array::<EventNotificationList>(1)?;
            let values = scope.vector::<EventFieldList>(event_count)?;
            Some(scope.finish(EventNotificationList {
                events: Some(values),
            }))
        };
        for notification in notifications {
            match notification {
                Notification::MonitoredItemNotification(value) => {
                    let value = value.materialize()?;
                    let target = data.as_mut().ok_or_else(|| {
                        Error::new(
                            StatusCode::BadInternalError,
                            "Missing prepared data-change body",
                        )
                    })?;
                    target
                        .append(value, |body, value| {
                            if let Some(values) = body.monitored_items.as_mut() {
                                values.push(value);
                            }
                        })
                        .map_err(|status| {
                            Error::new(status, "Cannot retain prepared data-change field")
                        })?;
                }
                Notification::Event(value) => {
                    let target = events.as_mut().ok_or_else(|| {
                        Error::new(StatusCode::BadInternalError, "Missing prepared event body")
                    })?;
                    target
                        .append(value, |body, value| {
                            if let Some(values) = body.events.as_mut() {
                                values.push(value);
                            }
                        })
                        .map_err(|status| {
                            Error::new(status, "Cannot retain prepared event field")
                        })?;
                }
            }
        }
        let scope = DecodeScope::new(budget);
        let count = usize::from(data.is_some()) + usize::from(events.is_some());
        let mut bodies = scope.vector::<ExtensionObject>(count)?;
        if let Some(data) = data {
            bodies.push(ExtensionObject::from(
                ExtensionBody::<DataChangeNotification>::from(data.map(Box::new)),
            ));
        }
        if let Some(events) = events {
            bodies.push(ExtensionObject::from(
                ExtensionBody::<EventNotificationList>::from(events.map(Box::new)),
            ));
        }
        Ok(SharedDecoded::from(scope.finish(NotificationMessage {
            sequence_number: sequence,
            publish_time: DateTime::from(*now),
            notification_data: Some(bodies),
        })))
    }

    fn status_message(
        &self,
        sequence: u32,
        now: &DateTimeUtc,
        status: StatusCode,
    ) -> EncodingResult<SharedDecoded<NotificationMessage>> {
        let scope = DecodeScope::new(&self.budget);
        let mut bodies = scope.vector::<ExtensionObject>(1)?;
        bodies.push(ExtensionObject::build(
            DecodeScope::new(&self.budget),
            |_| {
                Ok(StatusChangeNotification {
                    status,
                    diagnostic_info: Default::default(),
                })
            },
        )?);
        Ok(SharedDecoded::from(scope.finish(NotificationMessage {
            sequence_number: sequence,
            publish_time: DateTime::from(*now),
            notification_data: Some(bodies),
        })))
    }

    /// Prepare all message ownership first; source FIFO entries and sequence advance commit last.
    fn tick_monitored_items(&mut self, now: &DateTimeUtc) -> EncodingResult<()> {
        let scope = DecodeScope::new(&self.budget);
        let mut ids = scope.vector::<u32>(self.monitored_items.len())?;
        ids.extend(self.monitored_items.keys().copied());
        ids.sort_unstable();
        let mut triggered = scope.vector::<bool>(ids.len())?;
        triggered.resize(ids.len(), false);
        for source in self.monitored_items.values() {
            if source.is_sampling() {
                for target in source.pending_trigger_targets() {
                    if let Ok(index) = ids.binary_search(&target) {
                        if self
                            .monitored_items
                            .get(&target)
                            .is_some_and(MonitoredItem::is_sampling)
                        {
                            triggered[index] = true;
                        }
                    }
                }
            }
        }
        let mut drains = scope.vector::<PreparedDrain>(ids.len())?;
        let mut total = 0usize;
        for (index, id) in ids.iter().enumerate() {
            let Some(item) = self.monitored_items.get(id) else {
                continue;
            };
            let released = (triggered[index]
                && item.monitoring_mode() == opcua_types::MonitoringMode::Sampling)
                .then_some(item.notification_count());
            let limit = if released.is_some() {
                item.notification_count()
            } else {
                item.reportable_count()
            };
            let resend = self.resend_data
                && item.is_reporting()
                && self.resend_cursor.is_none_or(|cursor| *id > cursor)
                && item.prepare_current_value().is_some();
            total = total
                .checked_add(limit)
                .and_then(|count| count.checked_add(usize::from(resend)))
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "Publication count overflow",
                    )
                })?;
            drains.push(PreparedDrain {
                id: *id,
                count: 0,
                limit,
                released,
            });
        }
        if total == 0 {
            self.commit_monitored_batch(drains);
            self.resend_data = false;
            self.resend_cursor = None;
            self.publication_backlog = false;
            return Ok(());
        }
        if self.max_queued_notifications == 0 {
            let per_message = self.max_notifications_per_publish.max(1);
            let messages = if self.max_notifications_per_publish == 0 {
                1
            } else {
                (total - 1) / per_message + 1
            };
            let count_limit = self.budget.limit()
                / std::mem::size_of::<Option<SharedDecoded<NotificationMessage>>>().max(1);
            let desired = self
                .notifications
                .len()
                .saturating_add(messages)
                .min(count_limit);
            if desired > self.notifications.capacity() {
                self.notifications.resize(desired, true)?;
            }
        }
        let free = self.notifications.capacity() - self.notifications.len();
        if free == 0 {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Subscription publication FIFO has no free message slot",
            ));
        }
        let per_message = if self.max_notifications_per_publish == 0 {
            total
        } else {
            self.max_notifications_per_publish
        };
        let maximum = per_message.saturating_mul(free).min(total);
        let message_count = (maximum - 1) / per_message + 1;
        let mut messages = StagedVec::new(&scope, message_count)?;
        messages
            .reserve(message_count)
            .map_err(|status| Error::new(status, "Publication message slots refused"))?;
        let mut selected = StagedVec::new(&scope, per_message.min(maximum))?;
        let mut cursor = self.sequence_number.clone();
        let mut prepared = 0usize;
        let mut resend_cursor = self.resend_cursor;
        let mut complete = true;
        for drain in &mut drains {
            let id = drain.id;
            let Some(item) = self.monitored_items.get(&id) else {
                continue;
            };
            let mut taken = 0;
            while taken < drain.limit && prepared < maximum {
                selected.push_with(|| item.prepare_notification(taken))?;
                taken += 1;
                prepared += 1;
                if selected.as_slice().len() == per_message {
                    let next = StagedVec::new(&scope, per_message.min(maximum - prepared))?;
                    let batch = std::mem::replace(&mut selected, next);
                    messages.push_with(|| {
                        Self::make_notification_message(&self.budget, cursor.next(), batch, now)
                    })?;
                }
            }
            drain.count = taken;
            if taken != drain.limit {
                complete = false;
                break;
            }
            let wants_resend = self.resend_data
                && item.is_reporting()
                && self.resend_cursor.is_none_or(|value| id > value);
            if wants_resend {
                if let Some(value) = item.prepare_current_value() {
                    if prepared == maximum {
                        complete = false;
                        break;
                    }
                    selected.push_with(|| Ok(value))?;
                    prepared += 1;
                    if selected.as_slice().len() == per_message {
                        let next = StagedVec::new(&scope, per_message.min(maximum - prepared))?;
                        let batch = std::mem::replace(&mut selected, next);
                        messages.push_with(|| {
                            Self::make_notification_message(&self.budget, cursor.next(), batch, now)
                        })?;
                    }
                }
                resend_cursor = Some(id);
            }
        }
        if !selected.as_slice().is_empty() {
            messages.push_with(|| {
                Self::make_notification_message(&self.budget, cursor.next(), selected, now)
            })?;
        }
        self.notifications.append_staged(messages)?;
        self.commit_monitored_batch(drains);
        self.sequence_number = cursor;
        self.resend_cursor = resend_cursor;
        self.publication_backlog = !complete;
        if complete {
            self.resend_data = false;
            self.resend_cursor = None;
        }
        Ok(())
    }

    fn commit_monitored_batch(&mut self, drains: Vec<PreparedDrain>) {
        for drain in drains {
            if let Some(item) = self.monitored_items.get_mut(&drain.id) {
                item.commit_publication(drain.count, drain.released);
                item.commit_triggers();
            }
        }
        self.notified_monitored_items.retain(|id| {
            self.monitored_items
                .get(id)
                .is_some_and(|item| item.has_pending_work() || item.has_notifications())
        });
    }

    /// Reset the keep-alive counter to the maximum keep-alive count of the Subscription.
    /// The maximum keep-alive count is set by the Client when the Subscription is created
    /// and may be modified using the ModifySubscription Service
    pub(super) fn reset_keep_alive_counter(&mut self) {
        self.keep_alive_counter = self.max_keep_alive_counter;
    }

    /// Reset the lifetime counter to the value specified for the life time of the subscription
    /// in the create subscription service
    pub(super) fn reset_lifetime_counter(&mut self) {
        self.lifetime_counter = self.max_lifetime_counter;
    }

    /// Start or restart the publishing timer and decrement the LifetimeCounter Variable.
    pub(super) fn start_publishing_timer(&mut self) {
        self.lifetime_counter = self.lifetime_counter.saturating_sub(1);
        trace!("Decrementing life time counter {}", self.lifetime_counter);
    }

    /// The ID of this subscription.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The priority of this subscription.
    pub fn priority(&self) -> u8 {
        self.priority
    }

    pub(super) fn set_publishing_interval(&mut self, publishing_interval: Duration) {
        self.publishing_interval = publishing_interval;
        self.reset_lifetime_counter();
    }

    pub(super) fn set_max_lifetime_counter(&mut self, max_lifetime_counter: u32) {
        self.max_lifetime_counter = max_lifetime_counter;
    }

    pub(super) fn set_max_keep_alive_counter(&mut self, max_keep_alive_counter: u32) {
        self.max_keep_alive_counter = max_keep_alive_counter;
    }

    pub(super) fn set_priority(&mut self, priority: u8) {
        self.priority = priority;
    }

    pub(super) fn set_max_notifications_per_publish(&mut self, max_notifications_per_publish: u64) {
        self.max_notifications_per_publish = max_notifications_per_publish as usize;
    }

    pub(super) fn set_publishing_enabled(&mut self, publishing_enabled: bool) {
        self.publishing_enabled = publishing_enabled;
        if !publishing_enabled {
            self.publication_backlog = false;
        }
    }

    /// The publishing interval of this subscription.
    pub fn publishing_interval(&self) -> Duration {
        self.publishing_interval
    }

    /// Whether publishing is enabled on this subscription.
    pub fn publishing_enabled(&self) -> bool {
        self.publishing_enabled
    }

    /// The maximum number of notification messages queued for this subscription.
    pub fn max_queued_notifications(&self) -> usize {
        self.max_queued_notifications
    }

    /// The maximum number of notifications per notification message for this
    /// subscription.
    pub fn max_notifications_per_publish(&self) -> usize {
        self.max_notifications_per_publish
    }

    /// The current state of the subscription.
    pub fn state(&self) -> SubscriptionState {
        self.state
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use chrono::Utc;
    use ng_gateway_runtime::admission::ByteBudget;

    use crate::{
        subscriptions::monitored_item::{
            tests::MonitoredItemFixture, FilterType, SamplingInterval,
        },
        SubscriptionState,
    };
    use opcua_types::{
        admission::{shared::SharedDecoded, DecodeScope},
        AttributeId, DataChangeNotification, DataValue, DateTime, DateTimeUtc, EncodingResult,
        MonitoredItemNotification, MonitoringMode, NodeId, NotificationMessage, ReadValueId,
        StatusChangeNotification, StatusCode, Variant,
    };

    use super::{Subscription, SubscriptionSpecification, TickReason};

    fn data_notifications(message: &NotificationMessage) -> Vec<&MonitoredItemNotification> {
        let mut result = Vec::new();
        for body in message.notification_data.iter().flatten() {
            let notification = body
                .inner_as::<DataChangeNotification>()
                .expect("Expected a typed data-change notification body");
            result.extend(notification.monitored_items.iter().flatten());
        }
        result
    }

    fn offset(time: DateTimeUtc, time_inst: Instant, ms: u64) -> (DateTimeUtc, Instant) {
        (
            time + chrono::Duration::try_milliseconds(ms as i64).unwrap(),
            time_inst + Duration::from_millis(ms),
        )
    }

    #[test]
    fn tick() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut sub = Subscription::new(
            SubscriptionSpecification {
                id: 1,
                publishing_enabled: true,
                publishing_interval: Duration::from_millis(100),
                lifetime_counter: 100,
                keep_alive_counter: 20,
                priority: 1,
                max_queued_notifications: 100,
                max_notifications_per_publish: 1000,
            },
            &budget,
        )?;
        let start = Instant::now();
        let start_dt = Utc::now();

        sub.last_time_publishing_interval_elapsed = start;

        // Subscription is creating, handle the first tick.
        assert_eq!(sub.state, SubscriptionState::Creating);
        sub.tick(&start_dt, start, TickReason::TickTimerFired, true);
        assert_eq!(sub.state, SubscriptionState::Normal);
        assert!(!sub.first_message_sent);

        // Tick again before the publishing interval has elapsed, should change nothing.
        sub.tick(&start_dt, start, TickReason::TickTimerFired, true);
        assert_eq!(sub.state, SubscriptionState::Normal);
        assert!(!sub.first_message_sent);

        // Add a monitored item
        sub.insert(
            1,
            MonitoredItemFixture {
                id: 1,
                item_to_monitor: ReadValueId {
                    node_id: NodeId::null(),
                    attribute_id: AttributeId::Value as u32,
                    ..Default::default()
                },
                monitoring_mode: MonitoringMode::Reporting,
                filter: FilterType::None,
                sampling_interval: SamplingInterval::NonZero(Duration::from_millis(100)),
                discard_oldest: false,
                initial_value: Some(DataValue::new_now(123)),
            }
            .build(&budget, start)?,
        );
        // New tick at next publishing interval should produce something
        let (time, time_inst) = offset(start_dt, start, 100);
        sub.tick(&time, time_inst, TickReason::TickTimerFired, true);
        assert_eq!(sub.state, SubscriptionState::Normal);
        assert!(sub.first_message_sent);
        let notif = sub.take_notification().unwrap();
        let its = data_notifications(&notif);
        assert_eq!(its.len(), 1);
        assert_eq!(notif.sequence_number, 1);
        let m = its[0];
        assert_eq!(m.value.value, Some(Variant::Int32(123)));

        // Next tick produces nothing
        let (time, time_inst) = offset(start_dt, start, 200);

        sub.tick(&time, time_inst, TickReason::TickTimerFired, true);
        // State transitions to keep alive due to empty publish.
        assert_eq!(sub.state, SubscriptionState::KeepAlive);
        assert_eq!(sub.lifetime_counter, 98);
        assert!(sub.first_message_sent);
        assert!(sub.take_notification().is_none());

        // Enqueue a new notification
        sub.notify_data_value(
            &1,
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(
                    321,
                    DateTime::from(start_dt + chrono::Duration::milliseconds(300)),
                ))
            })?,
            start + Duration::from_millis(300),
        )?;
        let (time, time_inst) = offset(start_dt, start, 300);
        sub.tick(&time, time_inst, TickReason::TickTimerFired, true);
        // State transitions back to normal.
        assert_eq!(sub.state, SubscriptionState::Normal);
        assert!(sub.first_message_sent);
        assert_eq!(sub.lifetime_counter, 99);
        let notif = sub.take_notification().unwrap();
        let its = data_notifications(&notif);
        assert_eq!(notif.sequence_number, 2);
        assert_eq!(its.len(), 1);
        let m = its[0];
        assert_eq!(m.value.value, Some(Variant::Int32(321)));

        for i in 0..20 {
            let (time, time_inst) = offset(start_dt, start, 1000 + i * 100);
            sub.tick(&time, time_inst, TickReason::TickTimerFired, true);
            assert_eq!(sub.state, SubscriptionState::KeepAlive);
            assert_eq!(sub.lifetime_counter, (99 - i - 1) as u32);
            assert_eq!(sub.keep_alive_counter, (20 - i) as u32);
            assert!(sub.take_notification().is_none());
        }
        assert_eq!(sub.lifetime_counter, 79);
        assert_eq!(sub.keep_alive_counter, 1);

        // Tick one more time to get a keep alive
        let (time, time_inst) = offset(start_dt, start, 3000);
        sub.tick(&time, time_inst, TickReason::TickTimerFired, true);
        assert_eq!(sub.state, SubscriptionState::KeepAlive);
        assert_eq!(sub.lifetime_counter, 78);
        assert_eq!(sub.keep_alive_counter, 20);
        let notif = sub.take_notification().unwrap();
        let its = data_notifications(&notif);
        assert!(its.is_empty());
        // The next sequence number...
        assert_eq!(notif.sequence_number, 3);

        // Tick another 20 times to become late
        for i in 0..19 {
            let (time, time_inst) = offset(start_dt, start, 3100 + i * 100);
            sub.tick(&time, time_inst, TickReason::TickTimerFired, false);
            assert_eq!(sub.state, SubscriptionState::KeepAlive);
            assert_eq!(sub.lifetime_counter, (78 - i - 1) as u32);
        }

        // Tick another 58 times to expire
        for i in 0..58 {
            let (time, time_inst) = offset(start_dt, start, 5100 + i * 100);
            sub.tick(&time, time_inst, TickReason::TickTimerFired, false);
            assert_eq!(sub.state, SubscriptionState::Late);
            assert_eq!(sub.lifetime_counter, (58 - i) as u32);
        }
        assert_eq!(sub.lifetime_counter, 1);

        let (time, time_inst) = offset(start_dt, start, 20000);
        sub.tick(&time, time_inst, TickReason::TickTimerFired, false);
        assert_eq!(sub.state, SubscriptionState::Closed);
        let notif = sub.take_notification().unwrap();
        assert_eq!(notif.sequence_number, 3);
        assert_eq!(1, notif.notification_data.as_ref().unwrap().len());
        let status_change = notif.notification_data.as_ref().unwrap()[0]
            .inner_as::<StatusChangeNotification>()
            .unwrap();
        assert_eq!(status_change.status, StatusCode::BadTimeout);
        Ok(())
    }

    #[test]
    fn monitored_item_triggers() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut sub = Subscription::new(
            SubscriptionSpecification {
                id: 1,
                publishing_enabled: true,
                publishing_interval: Duration::from_millis(100),
                lifetime_counter: 100,
                keep_alive_counter: 20,
                priority: 1,
                max_queued_notifications: 100,
                max_notifications_per_publish: 1000,
            },
            &budget,
        )?;
        let start = Instant::now();
        let start_dt = Utc::now();

        sub.last_time_publishing_interval_elapsed = start;
        for i in 0..4 {
            sub.insert(
                i + 1,
                MonitoredItemFixture {
                    id: i + 1,
                    item_to_monitor: ReadValueId {
                        node_id: NodeId::null(),
                        attribute_id: AttributeId::Value as u32,
                        ..Default::default()
                    },
                    monitoring_mode: if i == 0 {
                        MonitoringMode::Reporting
                    } else if i == 3 {
                        MonitoringMode::Disabled
                    } else {
                        MonitoringMode::Sampling
                    },
                    filter: FilterType::None,
                    sampling_interval: SamplingInterval::NonZero(Duration::from_millis(100)),
                    discard_oldest: false,
                    initial_value: Some(DataValue::new_at(0, start_dt.into())),
                }
                .build(&budget, start)?,
            );
        }
        sub.get_mut(&1).unwrap().set_triggering(&[1, 2, 3, 4], &[]);
        // Notify the two sampling items and the disabled item
        let (otime, time_inst) = offset(start_dt, start, 100);
        let time = otime.into();
        sub.notify_data_value(
            &2,
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(1, time))
            })?,
            time_inst,
        )?;
        sub.notify_data_value(
            &3,
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(1, time))
            })?,
            time_inst,
        )?;
        sub.notify_data_value(
            &4,
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(1, time))
            })?,
            time_inst,
        )?;

        // Should not cause a notification
        sub.tick(&otime, time_inst, TickReason::TickTimerFired, true);
        assert!(sub.take_notification().is_none());

        // Notify the first item
        sub.notify_data_value(
            &1,
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(1, time))
            })?,
            time_inst,
        )?;
        let (time, time_inst) = offset(start_dt, start, 200);
        sub.tick(&time, time_inst, TickReason::TickTimerFired, true);
        let notif = sub.take_notification().unwrap();
        let its = data_notifications(&notif);
        assert_eq!(its.len(), 6);
        assert!(its.iter().all(|item| item.value.value.is_some()));
        Ok(())
    }
    #[test]
    fn future_pending_sample_preserves_keepalive_and_source_time() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                .expect("test budget admission")
        };
        let start = Instant::now();
        let wall = Utc::now();
        let source = DateTime::from(wall - chrono::Duration::hours(1));
        let mut sub = Subscription::new(
            SubscriptionSpecification {
                id: 1,
                publishing_enabled: true,
                publishing_interval: Duration::from_millis(100),
                lifetime_counter: 100,
                keep_alive_counter: 2,
                priority: 1,
                max_queued_notifications: 8,
                max_notifications_per_publish: 8,
            },
            &budget,
        )?;
        sub.last_time_publishing_interval_elapsed = start;
        sub.insert(
            1,
            MonitoredItemFixture {
                id: 1,
                item_to_monitor: ReadValueId {
                    attribute_id: AttributeId::Value as u32,
                    ..Default::default()
                },
                monitoring_mode: MonitoringMode::Reporting,
                filter: FilterType::None,
                sampling_interval: SamplingInterval::NonZero(Duration::from_secs(1)),
                discard_oldest: true,
                initial_value: Some(DataValue::new_at(0, source)),
            }
            .build(&budget, start)?,
        );
        sub.tick(&wall, start, TickReason::ReceivePublishRequest, true);
        let (time, clock) = offset(wall, start, 100);
        assert_eq!(
            sub.tick(&time, clock, TickReason::TickTimerFired, true),
            super::TickResult::Enqueued
        );
        assert_eq!(
            sub.take_notification()
                .expect("initial publication")
                .sequence_number,
            1
        );
        sub.notify_data_value(
            &1,
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(1, source))
            })?,
            start + Duration::from_millis(150),
        )?;
        for millis in [200, 300] {
            let (time, clock) = offset(wall, start, millis);
            sub.tick(&time, clock, TickReason::TickTimerFired, true);
            assert!(sub.take_notification().is_none());
        }
        let (time, clock) = offset(wall, start, 400);
        assert_eq!(
            sub.tick(&time, clock, TickReason::TickTimerFired, true),
            super::TickResult::Enqueued
        );
        let keepalive = sub
            .take_notification()
            .expect("future sample must not suppress keepalive");
        assert_eq!(keepalive.sequence_number, 2);
        assert!(data_notifications(&keepalive).is_empty());
        assert!(sub.get(&1).expect("monitored item").has_pending_work());
        let (time, clock) = offset(wall, start, 1000);
        assert_eq!(
            sub.tick(&time, clock, TickReason::TickTimerFired, true),
            super::TickResult::Enqueued
        );
        let notification = sub.take_notification().expect("due sample publication");
        assert_eq!(notification.sequence_number, 2);
        let values = data_notifications(&notification);
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].value.value, Some(Variant::Int32(1)));
        assert_eq!(values[0].value.source_timestamp, Some(source));
        Ok(())
    }

    #[test]
    fn captured_sampling_period_waits_for_source_deadline() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                .expect("test budget admission")
        };
        let start = Instant::now();
        let wall = Utc::now();
        let source = DateTime::from(wall);
        let mut sub = Subscription::new(
            SubscriptionSpecification {
                id: 1,
                publishing_enabled: true,
                publishing_interval: Duration::from_millis(100),
                lifetime_counter: 100,
                keep_alive_counter: 2,
                priority: 1,
                max_queued_notifications: 8,
                max_notifications_per_publish: 8,
            },
            &budget,
        )?;
        sub.last_time_publishing_interval_elapsed = start;
        sub.insert(
            1,
            MonitoredItemFixture {
                id: 1,
                item_to_monitor: ReadValueId {
                    attribute_id: AttributeId::Value as u32,
                    ..Default::default()
                },
                monitoring_mode: MonitoringMode::Reporting,
                filter: FilterType::None,
                sampling_interval: SamplingInterval::NonZero(Duration::from_millis(100)),
                discard_oldest: true,
                initial_value: Some(DataValue::new_at(0, source)),
            }
            .build(&budget, start)?,
        );
        sub.tick(&wall, start, TickReason::ReceivePublishRequest, true);
        let (time, clock) = offset(wall, start, 100);
        sub.tick(&time, clock, TickReason::TickTimerFired, true);
        sub.take_notification().expect("initial notification");
        // A real unchanged source poll at100ms advances the sampling phase to200ms.
        // Publishing by itself no longer samples the source or changes its period.
        sub.notify_data_value(
            &1,
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(0, source))
            })?,
            start + Duration::from_millis(100),
        )?;
        sub.notify_data_value(
            &1,
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(1, source))
            })?,
            start + Duration::from_millis(150),
        )?;
        for millis in [160, 170, 190] {
            let (time, clock) = offset(wall, start, millis);
            assert_eq!(
                sub.tick(&time, clock, TickReason::ReceivePublishRequest, true),
                super::TickResult::None
            );
            assert!(sub.take_notification().is_none());
            assert!(sub.get(&1).expect("monitored item").has_pending_work());
            assert_eq!(sub.get(&1).expect("monitored item").notification_count(), 0);
        }
        let (time, clock) = offset(wall, start, 200);
        assert_eq!(
            sub.tick(&time, clock, TickReason::TickTimerFired, true),
            super::TickResult::Enqueued
        );
        let notification = sub.take_notification().expect("publication cycle sample");
        let values = data_notifications(&notification);
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].value.value, Some(Variant::Int32(1)));
        assert_eq!(values[0].value.source_timestamp, Some(source));
        Ok(())
    }

    #[test]
    fn sampling_trigger_starts_after_link_and_releases_only_the_prepared_prefix(
    ) -> EncodingResult<()> {
        for message_slots in [1, 8] {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                    .expect("test budget admission")
            };
            let start = Instant::now();
            let wall = Utc::now();
            let source = DateTime::from(wall);
            let mut sub = Subscription::new(
                SubscriptionSpecification {
                    id: 1,
                    publishing_enabled: true,
                    publishing_interval: Duration::from_millis(100),
                    lifetime_counter: 100,
                    keep_alive_counter: 2,
                    priority: 1,
                    max_queued_notifications: message_slots,
                    max_notifications_per_publish: 1,
                },
                &budget,
            )?;
            sub.last_time_publishing_interval_elapsed = start;
            for (id, initial) in [(1, 0), (2, 10)] {
                sub.insert(
                    id,
                    MonitoredItemFixture {
                        id,
                        item_to_monitor: ReadValueId {
                            attribute_id: AttributeId::Value as u32,
                            ..Default::default()
                        },
                        monitoring_mode: MonitoringMode::Sampling,
                        filter: FilterType::None,
                        sampling_interval: SamplingInterval::Zero,
                        discard_oldest: false,
                        initial_value: Some(DataValue::new_at(initial, source)),
                    }
                    .build(&budget, start)?,
                );
            }
            sub.get_mut(&1)
                .expect("triggering item")
                .set_triggering(&[2], &[]);
            sub.tick(&wall, start, TickReason::ReceivePublishRequest, true);
            let (time, clock) = offset(wall, start, 100);
            assert_eq!(
                sub.tick(&time, clock, TickReason::TickTimerFired, true),
                super::TickResult::Enqueued
            );
            let keepalive = sub
                .take_notification()
                .expect("pre-link samples are not a trigger");
            assert!(data_notifications(&keepalive).is_empty());
            for (id, value) in [(1, 1), (2, 11)] {
                sub.notify_data_value(
                    &id,
                    SharedDecoded::build(DecodeScope::new(&budget), |_| {
                        Ok(DataValue::new_at(value, source))
                    })?,
                    start + Duration::from_millis(150),
                )?;
            }
            let (time, clock) = offset(wall, start, 200);
            let occupied = budget
                .reserve(budget.limit() - budget.used_bytes())
                .expect("test quota fill");
            assert_eq!(
                sub.tick(&time, clock, TickReason::TickTimerFired, true),
                super::TickResult::AdmissionFailed(StatusCode::BadEncodingLimitsExceeded)
            );
            assert_eq!(sub.get(&2).expect("target item").notification_count(), 2);
            assert_eq!(
                sub.get(&1)
                    .expect("triggering item")
                    .pending_trigger_targets()
                    .collect::<Vec<_>>(),
                [2]
            );
            drop(occupied);
            assert_eq!(
                sub.tick(&time, clock, TickReason::TickTimerFired, true),
                super::TickResult::Enqueued
            );
            let first = sub.take_notification().expect("triggered target prefix");
            assert_eq!(
                data_notifications(&first)[0].value.value,
                Some(Variant::Int32(10))
            );
            sub.notify_data_value(
                &2,
                SharedDecoded::build(DecodeScope::new(&budget), |_| {
                    Ok(DataValue::new_at(12, source))
                })?,
                start + Duration::from_millis(250),
            )?;
            let second = if message_slots == 1 {
                let (time, clock) = offset(wall, start, 260);
                assert_eq!(
                    sub.tick(&time, clock, TickReason::ReceivePublishRequest, true),
                    super::TickResult::Enqueued
                );
                sub.take_notification().expect("retained triggered prefix")
            } else {
                sub.take_notification()
                    .expect("second prepared triggered message")
            };
            assert_eq!(
                data_notifications(&second)[0].value.value,
                Some(Variant::Int32(11))
            );
            assert_eq!(sub.get(&2).expect("target item").notification_count(), 1);
            assert_eq!(sub.get(&2).expect("target item").reportable_count(), 0);
            assert!(!sub.notifications_available(false));
            sub.remove(&2).expect("deleted trigger target");
            sub.notify_data_value(
                &1,
                SharedDecoded::build(DecodeScope::new(&budget), |_| {
                    Ok(DataValue::new_at(2, source))
                })?,
                start + Duration::from_millis(350),
            )?;
            assert_eq!(
                sub.get(&1)
                    .expect("triggering item")
                    .pending_trigger_targets()
                    .count(),
                0
            );
        }
        Ok(())
    }
    #[test]
    fn disabled_full_data_fifo_does_not_block_keepalive_or_timeout_control() -> EncodingResult<()> {
        for count_limit in [0, 1] {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                    .expect("test budget admission")
            };
            let start = Instant::now();
            let wall = Utc::now();
            let mut sub = Subscription::new(
                SubscriptionSpecification {
                    id: 1,
                    publishing_enabled: true,
                    publishing_interval: Duration::from_millis(100),
                    lifetime_counter: 100,
                    keep_alive_counter: 1,
                    priority: 1,
                    max_queued_notifications: count_limit,
                    max_notifications_per_publish: 1,
                },
                &budget,
            )?;
            sub.last_time_publishing_interval_elapsed = start;
            sub.insert(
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
                    initial_value: Some(DataValue::value_only(Variant::Int32(123))),
                }
                .build(&budget, start)?,
            );
            sub.tick(&wall, start, TickReason::ReceivePublishRequest, true);
            let (time, clock) = offset(wall, start, 100);
            assert_eq!(
                sub.tick(&time, clock, TickReason::TickTimerFired, true),
                super::TickResult::Enqueued
            );
            assert_eq!(sub.notifications.len(), 1);
            sub.set_publishing_enabled(false);
            let (time, clock) = offset(wall, start, 200);
            sub.tick(&time, clock, TickReason::TickTimerFired, true);
            let (time, clock) = offset(wall, start, 300);
            assert_eq!(
                sub.tick(&time, clock, TickReason::TickTimerFired, true),
                super::TickResult::Enqueued
            );
            let keepalive = sub
                .take_notification()
                .expect("control response bypasses disabled data FIFO");
            assert_eq!(keepalive.sequence_number, 1);
            assert!(data_notifications(&keepalive).is_empty());
            assert!(sub.take_notification().is_none());
            assert_eq!(sub.notifications.len(), 1);
            sub.set_publishing_enabled(true);
            let notification = sub
                .take_notification()
                .expect("reenabled retained notification");
            assert_eq!(notification.sequence_number, 1);
            assert_eq!(
                data_notifications(&notification)[0].value.value,
                Some(Variant::Int32(123))
            );
            sub.notify_data_value(
                &1,
                SharedDecoded::build(DecodeScope::new(&budget), |_| {
                    Ok(DataValue::value_only(Variant::Int32(456)))
                })?,
                start + Duration::from_millis(350),
            )?;
            let (time, clock) = offset(wall, start, 400);
            sub.tick(&time, clock, TickReason::TickTimerFired, true);
            assert_eq!(sub.notifications.len(), 1);
            sub.set_publishing_enabled(false);
            sub.lifetime_counter = 1;
            let (time, clock) = offset(wall, start, 500);
            assert_eq!(
                sub.tick(&time, clock, TickReason::TickTimerFired, false),
                super::TickResult::Expired
            );
            let expired = sub.take_notification().expect("timeout control response");
            assert_eq!(
                expired.notification_data.as_ref().expect("status body")[0]
                    .inner_as::<StatusChangeNotification>()
                    .expect("typed status")
                    .status,
                StatusCode::BadTimeout
            );
            assert!(sub.notifications.is_empty());
        }
        Ok(())
    }
    #[test]
    fn lifetime_expiry_precedes_each_ordinary_timer_transition() -> EncodingResult<()> {
        for state in [
            SubscriptionState::Normal,
            SubscriptionState::Late,
            SubscriptionState::KeepAlive,
        ] {
            for publishing_enabled in [true, false] {
                let budget = {
                    let root = ByteBudget::control_bytes().expect("test root layout");
                    ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                        .expect("test budget admission")
                };
                let start = Instant::now();
                let wall = Utc::now();
                let mut sub = Subscription::new(
                    SubscriptionSpecification {
                        id: 1,
                        publishing_enabled,
                        publishing_interval: Duration::from_millis(100),
                        lifetime_counter: 100,
                        keep_alive_counter: 3,
                        priority: 1,
                        max_queued_notifications: 1,
                        max_notifications_per_publish: 1,
                    },
                    &budget,
                )?;
                sub.last_time_publishing_interval_elapsed = start;
                sub.state = state;
                sub.first_message_sent = true;
                sub.lifetime_counter = 1;
                let (time, clock) = offset(wall, start, 100);
                assert_eq!(
                    sub.tick(&time, clock, TickReason::TickTimerFired, false),
                    super::TickResult::Expired
                );
                assert_eq!(sub.state(), SubscriptionState::Closed);
                let message = sub.take_notification().expect("expiry control response");
                assert_eq!(
                    message.notification_data.as_ref().expect("status body")[0]
                        .inner_as::<StatusChangeNotification>()
                        .expect("typed status")
                        .status,
                    StatusCode::BadTimeout
                );
                assert!(sub.take_notification().is_none());
            }
        }
        Ok(())
    }
}
