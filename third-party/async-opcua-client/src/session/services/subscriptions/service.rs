use super::{ItemModificationSnapshot, ItemProperties, PreparedItemModification};
use crate::callback::SubscriptionCallback;
use opcua_types::admission::{buffer::StagedVec, cloning::AdmittedClone, DecodeScope, Decoded};
use opcua_types::session::SessionAuthenticationToken;
use opcua_types::Error;
use std::time::{Duration, Instant};

use crate::{
    session::{
        process_service_result, process_unexpected_response,
        request_builder::{builder_base, builder_debug, builder_error, RequestHeaderBuilder},
        services::subscriptions::{PreInsertMonitoredItems, Subscription},
        session_error,
    },
    Session, UARequest,
};
use opcua_core::{handle::AtomicHandle, sync::Mutex, trace_lock, ResponseMessage};
use opcua_types::{
    CreateMonitoredItemsRequest, CreateSubscriptionRequest, CreateSubscriptionResponse,
    DeleteMonitoredItemsRequest, DeleteMonitoredItemsResponse, DeleteSubscriptionsRequest,
    DeleteSubscriptionsResponse, DiagnosticInfo, IntegerId, ModifyMonitoredItemsRequest,
    ModifyMonitoredItemsResponse, ModifySubscriptionRequest, ModifySubscriptionResponse,
    MonitoredItemCreateRequest, MonitoredItemCreateResult, MonitoredItemModifyRequest,
    MonitoredItemModifyResult, MonitoringMode, MonitoringParameters, NotificationMessage,
    PublishRequest, PublishResponse, ReadValueId, RepublishRequest, RepublishResponse,
    ResponseHeader, SetMonitoringModeRequest, SetMonitoringModeResponse, SetPublishingModeRequest,
    SetPublishingModeResponse, SetTriggeringRequest, SetTriggeringResponse, StatusCode,
    SubscriptionAcknowledgement, TimestampsToReturn, TransferResult, TransferSubscriptionsRequest,
    TransferSubscriptionsResponse,
};

use super::revision::SubscriptionRevision;
use super::state::SubscriptionState;

/// Create a subscription by sending a [`CreateSubscriptionRequest`] to the server.
///
/// See OPC UA Part 4 - Services 5.13.2 for complete description of the service and error responses.
pub struct CreateSubscription {
    publishing_interval: Duration,
    lifetime_count: u32,
    keep_alive_count: u32,
    max_notifications_per_publish: u32,
    publishing_enabled: bool,
    priority: u8,
    deadline: Option<Instant>,

    header: RequestHeaderBuilder,
}

builder_base!(CreateSubscription);

impl CreateSubscription {
    /// Construct a new call to the `CreateSubscription` service.
    pub fn new(session: &Session) -> Self {
        Self {
            publishing_interval: Duration::from_millis(500),
            lifetime_count: 60,
            keep_alive_count: 20,
            max_notifications_per_publish: 0,
            publishing_enabled: true,
            priority: 0,
            deadline: None,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `CreateSubscription` service, setting header parameters manually.
    pub fn new_manual(
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            publishing_interval: Duration::from_millis(500),
            lifetime_count: 60,
            keep_alive_count: 20,
            max_notifications_per_publish: 0,
            publishing_enabled: true,
            priority: 0,
            deadline: None,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// The requested publishing interval defines the cyclic rate that
    /// the Subscription is being requested to return Notifications to the Client. This interval
    /// is expressed in milliseconds. This interval is represented by the publishing timer in the
    /// Subscription state table. The negotiated value for this parameter returned in the
    /// response is used as the default sampling interval for MonitoredItems assigned to this
    /// Subscription. If the requested value is 0 or negative, the server shall revise with the
    /// fastest supported publishing interval in milliseconds.
    pub fn publishing_interval(mut self, interval: Duration) -> Self {
        self.publishing_interval = interval;
        self
    }

    /// Requested lifetime count. The lifetime count shall be a minimum of
    /// three times the keep keep-alive count. When the publishing timer has expired this
    /// number of times without a Publish request being available to send a NotificationMessage,
    /// then the Subscription shall be deleted by the Server.
    pub fn max_lifetime_count(mut self, lifetime_count: u32) -> Self {
        self.lifetime_count = lifetime_count;
        self
    }

    /// Requested maximum keep-alive count. When the publishing timer has
    /// expired this number of times without requiring any NotificationMessage to be sent, the
    /// Subscription sends a keep-alive Message to the Client. The negotiated value for this
    /// parameter is returned in the response. If the requested value is 0, the server shall
    /// revise with the smallest supported keep-alive count.
    pub fn max_keep_alive_count(mut self, keep_alive_count: u32) -> Self {
        self.keep_alive_count = keep_alive_count;
        self
    }

    /// The maximum number of notifications that the Client
    /// wishes to receive in a single Publish response. A value of zero indicates that there is
    /// no limit. The number of notifications per Publish is the sum of monitoredItems in
    /// the DataChangeNotification and events in the EventNotificationList.
    pub fn max_notifications_per_publish(mut self, max_notifications_per_publish: u32) -> Self {
        self.max_notifications_per_publish = max_notifications_per_publish;
        self
    }

    /// Indicates the relative priority of the Subscription. When more than one
    /// Subscription needs to send Notifications, the Server should de-queue a Publish request
    /// to the Subscription with the highest priority number. For Subscriptions with equal
    /// priority the Server should de-queue Publish requests in a round-robin fashion.
    pub fn priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }

    /// A boolean parameter with the following values - `true` publishing
    /// is enabled for the Subscription, `false`, publishing is disabled for the Subscription.
    /// The value of this parameter does not affect the value of the monitoring mode Attribute of
    /// MonitoredItems.
    pub fn publishing_enabled(mut self, publishing_enabled: bool) -> Self {
        self.publishing_enabled = publishing_enabled;
        self
    }

    /// Bound renewal, queueing, writes and response waiting by the original deadline.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self.header.header.timeout_hint = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u32::MAX as u128) as u32;
        self
    }
}

impl UARequest for CreateSubscription {
    type Out = CreateSubscriptionResponse;

    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let request = CreateSubscriptionRequest {
                request_header: self.header.header,
                requested_publishing_interval: self.publishing_interval.as_millis() as f64,
                requested_lifetime_count: self.lifetime_count,
                requested_max_keep_alive_count: self.keep_alive_count,
                max_notifications_per_publish: self.max_notifications_per_publish,
                publishing_enabled: self.publishing_enabled,
                priority: self.priority,
            };

            let deadline = self
                .deadline
                .or_else(|| Instant::now().checked_add(self.header.timeout))
                .ok_or(StatusCode::BadTimeout)?;
            let response = channel.send_until(request, deadline).await?;

            response
                .try_map(|response| {
                    if let ResponseMessage::CreateSubscription(response) = response {
                        process_service_result(&response.response_header)?;
                        builder_debug!(
                            self,
                            "create_subscription, created a subscription with id {}",
                            response.subscription_id
                        );
                        Ok(*response)
                    } else {
                        builder_error!(self, "create_subscription failed {:?}", response);
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

/// Modifies a subscription by sending a [`ModifySubscriptionRequest`] to the server.
///
/// See OPC UA Part 4 - Services 5.13.3 for complete description of the service and error responses.
#[derive(Clone)]
pub struct ModifySubscription {
    subscription_id: u32,
    publishing_interval: Duration,
    lifetime_count: u32,
    keep_alive_count: u32,
    max_notifications_per_publish: u32,
    priority: u8,

    header: RequestHeaderBuilder,
}

builder_base!(ModifySubscription);

impl ModifySubscription {
    /// Construct a new call to the `ModifySubscription` service.
    pub fn new(subscription_id: u32, session: &Session) -> Self {
        Self {
            subscription_id,
            publishing_interval: Duration::from_millis(500),
            lifetime_count: 60,
            keep_alive_count: 20,
            max_notifications_per_publish: 0,
            priority: 0,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `ModifySubscription` service, setting header parameters manually.
    pub fn new_manual(
        subscription_id: u32,
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_id,
            publishing_interval: Duration::from_millis(500),
            lifetime_count: 60,
            keep_alive_count: 20,
            max_notifications_per_publish: 0,
            priority: 0,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// The requested publishing interval defines the cyclic rate that
    /// the Subscription is being requested to return Notifications to the Client. This interval
    /// is expressed in milliseconds. This interval is represented by the publishing timer in the
    /// Subscription state table. The negotiated value for this parameter returned in the
    /// response is used as the default sampling interval for MonitoredItems assigned to this
    /// Subscription. If the requested value is 0 or negative, the server shall revise with the
    /// fastest supported publishing interval in milliseconds.
    pub fn publishing_interval(mut self, interval: Duration) -> Self {
        self.publishing_interval = interval;
        self
    }

    /// Requested lifetime count. The lifetime count shall be a minimum of
    /// three times the keep keep-alive count. When the publishing timer has expired this
    /// number of times without a Publish request being available to send a NotificationMessage,
    /// then the Subscription shall be deleted by the Server.
    pub fn max_lifetime_count(mut self, lifetime_count: u32) -> Self {
        self.lifetime_count = lifetime_count;
        self
    }

    /// Requested maximum keep-alive count. When the publishing timer has
    /// expired this number of times without requiring any NotificationMessage to be sent, the
    /// Subscription sends a keep-alive Message to the Client. The negotiated value for this
    /// parameter is returned in the response. If the requested value is 0, the server shall
    /// revise with the smallest supported keep-alive count.
    pub fn max_keep_alive_count(mut self, keep_alive_count: u32) -> Self {
        self.keep_alive_count = keep_alive_count;
        self
    }

    /// The maximum number of notifications that the Client
    /// wishes to receive in a single Publish response. A value of zero indicates that there is
    /// no limit. The number of notifications per Publish is the sum of monitoredItems in
    /// the DataChangeNotification and events in the EventNotificationList.
    pub fn max_notifications_per_publish(mut self, max_notifications_per_publish: u32) -> Self {
        self.max_notifications_per_publish = max_notifications_per_publish;
        self
    }

    /// Indicates the relative priority of the Subscription. When more than one
    /// Subscription needs to send Notifications, the Server should de-queue a Publish request
    /// to the Subscription with the highest priority number. For Subscriptions with equal
    /// priority the Server should de-queue Publish requests in a round-robin fashion.
    pub fn priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }
}

impl UARequest for ModifySubscription {
    type Out = ModifySubscriptionResponse;

    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            if self.subscription_id == 0 {
                builder_error!(
                    self,
                    "modify_subscription, subscription id must be non-zero"
                );
                return Err(StatusCode::BadInvalidArgument.into());
            }

            let request = ModifySubscriptionRequest {
                request_header: self.header.header,
                subscription_id: self.subscription_id,
                requested_publishing_interval: self.publishing_interval.as_millis() as f64,
                requested_lifetime_count: self.lifetime_count,
                requested_max_keep_alive_count: self.keep_alive_count,
                max_notifications_per_publish: self.max_notifications_per_publish,
                priority: self.priority,
            };

            let response = channel.send(request, self.header.timeout).await?;

            response
                .try_map(|response| {
                    if let ResponseMessage::ModifySubscription(response) = response {
                        process_service_result(&response.response_header)?;
                        builder_debug!(
                            self,
                            "modify_subscription success for {}",
                            self.subscription_id
                        );
                        Ok(*response)
                    } else {
                        builder_debug!(self, "modify_subscription failed");
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

/// Changes the publishing mode of subscriptions by sending a [`SetPublishingModeRequest`] to the server.
///
/// See OPC UA Part 4 - Services 5.13.4 for complete description of the service and error responses.
#[derive(Clone)]
pub struct SetPublishingMode {
    subscription_ids: Vec<u32>,
    publishing_enabled: bool,

    header: RequestHeaderBuilder,
}

builder_base!(SetPublishingMode);

impl SetPublishingMode {
    /// Construct a new call to the `SetPublishingMode` service.
    pub fn new(publishing_enabled: bool, session: &Session) -> Self {
        Self {
            subscription_ids: Vec::new(),
            publishing_enabled,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `SetPublishingMode` service, setting header parameters manually.
    pub fn new_manual(
        publishing_enabled: bool,
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_ids: Vec::new(),
            publishing_enabled,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// Set the subscription IDs to update, overwriting any that were added previously.
    pub fn subscription_ids(mut self, subscription_ids: Vec<u32>) -> Self {
        self.subscription_ids = subscription_ids;
        self
    }

    /// Add a subscription ID to update.
    pub fn subscription(mut self, subscription_id: u32) -> Self {
        self.subscription_ids.push(subscription_id);
        self
    }
}

impl UARequest for SetPublishingMode {
    type Out = SetPublishingModeResponse;

    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
        builder_debug!(
            self,
            "set_publishing_mode, for subscriptions {:?}, publishing enabled {}",
            self.subscription_ids,
            self.publishing_enabled
        );
        if self.subscription_ids.is_empty() {
            builder_error!(
                self,
                "set_publishing_mode, no subscription ids were provided"
            );
            return Err(StatusCode::BadNothingToDo.into());
        }

        let request = SetPublishingModeRequest {
            request_header: self.header.header,
            publishing_enabled: self.publishing_enabled,
            subscription_ids: Some(self.subscription_ids.clone()),
        };
        let response = channel.send(request, self.header.timeout).await?;
        response.try_map(|response| {
        if let ResponseMessage::SetPublishingMode(response) = response {
            process_service_result(&response.response_header)?;
            let num_results = response
                .results
                .as_ref()
                .map(|l| l.len())
                .unwrap_or_default();

            if num_results != self.subscription_ids.len() {
                builder_error!(
                    self,
                    "set_publishing_mode returned an incorrect number of results. Expected {}, got {}",
                    self.subscription_ids.len(),
                    num_results
                );
                return Err(StatusCode::BadUnexpectedError);
            }

            builder_debug!(self, "set_publishing_mode success");
            Ok(*response)
        } else {
            builder_error!(self, "set_publishing_mode failed {:?}", response);
            Err(process_unexpected_response(&response))
        }
        }).map_err(Error::from)

        }.await.map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

/// Receive notifications while retaining actual acknowledged-input ownership through encoding.
pub struct Publish {
    header: RequestHeaderBuilder,
    acks: Option<Decoded<Vec<SubscriptionAcknowledgement>>>,
    deadline: Option<Instant>,
}

builder_base!(Publish);

impl Publish {
    /// Construct a Publish in the original managed session.
    pub fn new(session: &Session) -> Self {
        Self {
            header: RequestHeaderBuilder::new_from_session(session),
            acks: None,
            deadline: None,
        }
        .timeout(session.publish_timeout)
    }

    /// Construct a Publish with an explicit original credential and relative timeout.
    pub fn new_manual(
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
            acks: None,
            deadline: None,
        }
    }

    /// Transfer a fully admitted original-domain wire vector; no raw or clone-before-admission path exists.
    pub fn acks(mut self, acks: Decoded<Vec<SubscriptionAcknowledgement>>) -> Self {
        self.acks = Some(acks);
        self
    }

    /// Bind all preparation, renewal, queueing and I/O to the original absolute deadline.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.header.header.timeout_hint = remaining
            .as_millis()
            .saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ))
            .min(u128::from(u32::MAX)) as u32;
        self.deadline = Some(deadline);
        self
    }
}

impl UARequest for Publish {
    type Out = PublishResponse;
    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let deadline = self
                .deadline
                .or_else(|| Instant::now().checked_add(self.header.timeout))
                .filter(|deadline| *deadline > Instant::now())
                .ok_or(StatusCode::BadTimeout)?;
            let budget = channel
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            let count = self.acks.as_ref().map_or(0, |acks| acks.len());
            builder_debug!(self, "publish, acknowledgement count {}", count);
            let request = if let Some(mut acks) = self.acks {
                if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                    acks.allocation_budget(),
                    &budget,
                ) {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                        "Publish acknowledgements belong to another allocation domain",
                    ));
                }
                acks.reserve_array::<PublishRequest>(1)?;
                acks.map(|acks| PublishRequest {
                    request_header: self.header.header,
                    subscription_acknowledgements: if acks.is_empty() { None } else { Some(acks) },
                })
            } else {
                let scope = opcua_types::admission::DecodeScope::new(&budget);
                scope.reserve_array::<PublishRequest>(1)?;
                scope.finish(PublishRequest {
                    request_header: self.header.header,
                    subscription_acknowledgements: None,
                })
            };
            let response = channel
                .send_admitted_until(request.map(Into::into), deadline)
                .await?;
            response
                .try_map(|response| {
                    if let ResponseMessage::Publish(response) = response {
                        process_service_result(&response.response_header)?;
                        if response.results.as_ref().map_or(0, Vec::len) != count {
                            return Err(StatusCode::BadUnexpectedError);
                        }
                        Ok(*response)
                    } else {
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: Error| error.with_request_handle(request_handle))
    }
}

/// Republishes notifications from a subscription by sending a [`RepublishRequest`] to the server.
///
/// See OPC UA Part 4 - Services 5.13.6 for complete description of the service and error responses.
pub struct Republish {
    subscription_id: u32,
    retransmit_sequence_number: u32,

    deadline: Option<Instant>,
    header: RequestHeaderBuilder,
}

builder_base!(Republish);

impl Republish {
    /// Construct a new call to the `Republish` service.
    pub fn new(subscription_id: u32, retransmit_sequence_number: u32, session: &Session) -> Self {
        Self {
            subscription_id,
            retransmit_sequence_number,
            deadline: None,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `Republish` service, setting header parameters manually.
    pub fn new_manual(
        subscription_id: u32,
        retransmit_sequence_number: u32,
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_id,
            retransmit_sequence_number,
            deadline: None,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }
    /// Preserve the original finite request/recovery deadline through every native queue and I/O stage.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.header.header.timeout_hint = remaining
            .as_millis()
            .saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ))
            .min(u128::from(u32::MAX)) as u32;
        self.deadline = Some(deadline);
        self
    }
}

impl UARequest for Republish {
    type Out = RepublishResponse;
    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let deadline = self
                .deadline
                .or_else(|| Instant::now().checked_add(self.header.timeout))
                .filter(|deadline| *deadline > Instant::now())
                .ok_or(StatusCode::BadTimeout)?;
            if self.subscription_id == 0 || self.retransmit_sequence_number == 0 {
                return Err(Error::from(StatusCode::BadInvalidArgument));
            }
            let budget = channel
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            let scope = DecodeScope::new(&budget);
            scope.reserve_array::<RepublishRequest>(1)?;
            let sequence = self.retransmit_sequence_number;
            let request = RepublishRequest {
                request_header: self.header.header,
                subscription_id: self.subscription_id,
                retransmit_sequence_number: self.retransmit_sequence_number,
            };

            let response = channel
                .send_admitted_until(scope.finish(request).map(Into::into), deadline)
                .await?;

            response
                .try_map(|response| {
                    if let ResponseMessage::Republish(response) = response {
                        process_service_result(&response.response_header)?;
                        if response.notification_message.sequence_number != sequence
                            || !response
                                .notification_message
                                .notification_data
                                .as_ref()
                                .is_some_and(|data| !data.is_empty())
                        {
                            return Err(StatusCode::BadUnexpectedError);
                        }
                        Ok(*response)
                    } else {
                        builder_error!(self, "republish failed {:?}", response);
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

/// Transfers Subscriptions and their MonitoredItems from one Session to another. For example,
/// a Client may need to reopen a Session and then transfer its Subscriptions to that Session.
/// It may also be used by one Client to take over a Subscription from another Client by
/// transferring the Subscription to its Session.
///
/// Note that if you call this manually, you will need to register the
/// subscriptions in the subscription state ([`Session::subscription_state`]) in order to
/// receive notifications.
///
/// See OPC UA Part 4 - Services 5.13.7 for complete description of the service and error responses.
///
pub struct TransferSubscriptions {
    subscription_ids: Option<Decoded<Vec<u32>>>,
    deadline: Option<Instant>,
    send_initial_values: bool,

    header: RequestHeaderBuilder,
}

builder_base!(TransferSubscriptions);

impl TransferSubscriptions {
    /// Construct a new call to the `TransferSubscriptions` service.
    pub fn new(session: &Session) -> Self {
        Self {
            subscription_ids: None,
            deadline: None,
            send_initial_values: false,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `TransferSubscriptions` service, setting header parameters manually.
    pub fn new_manual(
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_ids: None,
            deadline: None,
            send_initial_values: false,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }
    /// A boolean parameter with the following values - `true` the first
    /// publish response shall contain the current values of all monitored items in the subscription,
    /// `false`, the first publish response shall contain only the value changes since the last
    /// publish response was sent.
    pub fn send_initial_values(mut self, send_initial_values: bool) -> Self {
        self.send_initial_values = send_initial_values;
        self
    }

    /// Set the subscription IDs to transfer, overwriting any that were added previously.
    pub fn subscription_ids(mut self, subscription_ids: Decoded<Vec<u32>>) -> Self {
        self.subscription_ids = Some(subscription_ids);
        self
    }

    /// Bound preparation, renewal, queueing and native I/O by one original finite deadline.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.header.header.timeout_hint = remaining
            .as_millis()
            .saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ))
            .min(u128::from(u32::MAX)) as u32;
        self.deadline = Some(deadline);
        self
    }
}

impl UARequest for TransferSubscriptions {
    type Out = TransferSubscriptionsResponse;
    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let deadline = self
                .deadline
                .or_else(|| Instant::now().checked_add(self.header.timeout))
                .filter(|deadline| *deadline > Instant::now())
                .ok_or(StatusCode::BadTimeout)?;
            let mut ids = self
                .subscription_ids
                .filter(|ids| !ids.is_empty())
                .ok_or(StatusCode::BadNothingToDo)?;
            let budget = channel
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                ids.allocation_budget(),
                &budget,
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Transfer IDs belong to another allocation domain",
                ));
            }
            let count = ids.len();
            ids.reserve_array::<TransferSubscriptionsRequest>(1)?;
            let request = ids.map(|ids| TransferSubscriptionsRequest {
                request_header: self.header.header,
                subscription_ids: Some(ids),
                send_initial_values: self.send_initial_values,
            });
            let response = channel
                .send_admitted_until(request.map(Into::into), deadline)
                .await?;
            response
                .try_map(|response| {
                    if let ResponseMessage::TransferSubscriptions(response) = response {
                        process_service_result(&response.response_header)?;
                        if response.results.as_ref().map_or(0, Vec::len) != count {
                            return Err(StatusCode::BadUnexpectedError);
                        }
                        Ok(*response)
                    } else {
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: Error| error.with_request_handle(request_handle))
    }
}

/// Deletes subscriptions by sending a [`DeleteSubscriptionsRequest`] to the server with the list
/// of subscriptions to delete.
///
/// See OPC UA Part 4 - Services 5.13.8 for complete description of the service and error responses.
pub struct DeleteSubscriptions {
    subscription_ids: Option<Decoded<Vec<u32>>>,
    deadline: Option<Instant>,

    header: RequestHeaderBuilder,
}

builder_base!(DeleteSubscriptions);

impl DeleteSubscriptions {
    /// Construct a new call to the `DeleteSubscriptions` service.
    pub fn new(session: &Session) -> Self {
        Self {
            subscription_ids: None,
            deadline: None,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `DeleteSubscriptions` service, setting header parameters manually.
    pub fn new_manual(
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_ids: None,
            deadline: None,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// Set the subscription IDs to delete, overwriting any that were added previously.
    pub fn subscription_ids(mut self, subscription_ids: Decoded<Vec<u32>>) -> Self {
        self.subscription_ids = Some(subscription_ids);
        self
    }

    /// Bound input preparation, security renewal, queueing and I/O by one original deadline.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.header.header.timeout_hint = remaining
            .as_millis()
            .saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ))
            .min(u128::from(u32::MAX)) as u32;
        self.deadline = Some(deadline);
        self
    }
}

impl UARequest for DeleteSubscriptions {
    type Out = DeleteSubscriptionsResponse;

    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let deadline = self
                .deadline
                .or_else(|| Instant::now().checked_add(self.header.timeout))
                .filter(|deadline| *deadline > Instant::now())
                .ok_or(StatusCode::BadTimeout)?;

            let mut values = self
                .subscription_ids
                .filter(|values| !values.is_empty())
                .ok_or(StatusCode::BadNothingToDo)?;
            let budget = channel
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                values.allocation_budget(),
                &budget,
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Item request belongs to another allocation domain",
                ));
            }
            let count = values.len();
            values.reserve_array::<DeleteSubscriptionsRequest>(1)?;
            let request = values.map(|values| DeleteSubscriptionsRequest {
                request_header: self.header.header,
                subscription_ids: Some(values),
            });
            let response = channel
                .send_admitted_until(request.map(Into::into), deadline)
                .await?;
            response
                .try_map(|response| {
                    if let ResponseMessage::DeleteSubscriptions(response) = response {
                        process_service_result(&response.response_header)?;
                        if response.results.as_ref().map_or(0, Vec::len) != count {
                            return Err(StatusCode::BadUnexpectedError);
                        }
                        Ok(*response)
                    } else {
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: Error| error.with_request_handle(request_handle))
    }
}

/// Creates monitored items on a subscription by sending a [`CreateMonitoredItemsRequest`] to the server.
///
/// See OPC UA Part 4 - Services 5.12.2 for complete description of the service and error responses.
pub struct CreateMonitoredItems<'a> {
    subscription_id: u32,
    timestamps_to_return: TimestampsToReturn,
    items_to_create: Option<Decoded<Vec<MonitoredItemCreateRequest>>>,
    handle: &'a AtomicHandle,
    assign_client_handles: bool,

    header: RequestHeaderBuilder,
    deadline: Option<Instant>,
}

builder_base!(CreateMonitoredItems<'a>);

impl<'a> CreateMonitoredItems<'a> {
    /// Construct a new call to the `CreateMonitoredItems` service.
    pub fn new(subscription_id: u32, session: &'a Session) -> Self {
        Self {
            subscription_id,
            timestamps_to_return: TimestampsToReturn::Neither,
            items_to_create: None,
            handle: &session.monitored_item_handle,
            header: RequestHeaderBuilder::new_from_session(session),
            deadline: None,
            assign_client_handles: true,
        }
    }

    /// Construct a new call to the `CreateMonitoredItems` service, setting header parameters manually.
    pub fn new_manual(
        subscription_id: u32,
        monitored_item_handle: &'a AtomicHandle,
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_id,
            timestamps_to_return: TimestampsToReturn::Neither,
            items_to_create: None,
            handle: monitored_item_handle,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
            deadline: None,
            assign_client_handles: true,
        }
    }

    /// Recovery retains every explicitly assigned handle, including legal wire value zero.
    pub(super) fn preserve_client_handles(mut self) -> Self {
        self.assign_client_handles = false;
        self
    }

    /// An enumeration that specifies the timestamp Attributes to be transmitted for each MonitoredItem.
    pub fn timestamps_to_return(mut self, timestamps_to_return: TimestampsToReturn) -> Self {
        self.timestamps_to_return = timestamps_to_return;
        self
    }

    /// Set the monitored items to create, overwriting any that were added previously.
    pub fn items_to_create(
        mut self,
        items_to_create: Decoded<Vec<MonitoredItemCreateRequest>>,
    ) -> Self {
        self.items_to_create = Some(items_to_create);
        self
    }

    /// Bound every native stage by the caller's unchanged initialization deadline.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.header.header.timeout_hint = remaining
            .as_millis()
            .saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ))
            .min(u128::from(u32::MAX)) as u32;
        self
    }
}

#[derive(Debug)]
/// The result of a [`CreateMonitoredItems`] request, including
/// the requested parameters.
pub struct CreatedMonitoredItem {
    /// The monitored item result, including revised parameters.
    pub result: MonitoredItemCreateResult,
    /// The requested parameters.
    pub requested_parameters: MonitoringParameters,
    /// The requested monitoring mode.
    pub monitoring_mode: MonitoringMode,
    /// The requested item to monitor.
    pub item_to_monitor: ReadValueId,
}

#[derive(Debug)]
/// The result of a [`CreateMonitoredItems`] request, including
/// the requested items.
pub struct CreateMonitoredItemsResult {
    /// The original response header.
    pub response_header: ResponseHeader,
    /// Optional diagnostic information, if requested.
    pub diagnostic_infos: Option<Vec<DiagnosticInfo>>,
    /// Created monitored items, with the requested parameters.
    pub results: Vec<CreatedMonitoredItem>,
}

impl UARequest for CreateMonitoredItems<'_> {
    type Out = CreateMonitoredItemsResult;
    async fn send<'a>(
        mut self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let deadline = self
                .deadline
                .or_else(|| Instant::now().checked_add(self.header.timeout))
                .filter(|deadline| *deadline > Instant::now())
                .ok_or(StatusCode::BadTimeout)?;
            if self.subscription_id == 0 {
                return Err(Error::from(StatusCode::BadSubscriptionIdInvalid));
            }
            let original = self
                .items_to_create
                .take()
                .filter(|items| !items.is_empty())
                .ok_or(StatusCode::BadNothingToDo)?;
            let budget = channel
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                original.allocation_budget(),
                &budget,
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "CreateMonitoredItems input belongs to another domain",
                ));
            }
            let original = original.map(|mut items| {
                for item in &mut items {
                    if self.assign_client_handles && item.requested_parameters.client_handle == 0 {
                        item.requested_parameters.client_handle = self.handle.next();
                    }
                }
                items
            });
            let count = original.len();
            let scope = DecodeScope::new(&budget);
            let mut wire = scope.vector::<MonitoredItemCreateRequest>(count)?;
            for item in original.iter() {
                wire.push(item.try_clone(&scope)?);
            }
            scope.reserve_array::<CreateMonitoredItemsRequest>(1)?;
            let wire = scope.finish(CreateMonitoredItemsRequest {
                request_header: self.header.header,
                subscription_id: self.subscription_id,
                timestamps_to_return: self.timestamps_to_return,
                items_to_create: Some(wire),
            });
            let mut response = channel
                .send_admitted_until(wire.map(Into::into), deadline)
                .await?;
            if let ResponseMessage::CreateMonitoredItems(body) = response.as_ref() {
                process_service_result(&body.response_header)?;
                if body.results.as_ref().map_or(0, Vec::len) != count {
                    return Err(Error::from(StatusCode::BadUnexpectedError));
                }
            } else {
                return Err(Error::from(process_unexpected_response(&response)));
            }
            response.reserve_array::<CreatedMonitoredItem>(count)?;
            response
                .merge(original, |response, items| (response, items))?
                .try_map(|(response, items)| {
                    let ResponseMessage::CreateMonitoredItems(response) = response else {
                        return Err(StatusCode::BadUnexpectedError);
                    };
                    let mut created = Vec::new();
                    created
                        .try_reserve_exact(count)
                        .map_err(|_| StatusCode::BadOutOfMemory)?;
                    created.extend(
                        response
                            .results
                            .unwrap_or_default()
                            .into_iter()
                            .zip(items)
                            .map(|(result, item)| CreatedMonitoredItem {
                                result,
                                requested_parameters: item.requested_parameters,
                                monitoring_mode: item.monitoring_mode,
                                item_to_monitor: item.item_to_monitor,
                            }),
                    );
                    Ok(CreateMonitoredItemsResult {
                        response_header: response.response_header,
                        diagnostic_infos: response.diagnostic_infos,
                        results: created,
                    })
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: Error| error.with_request_handle(request_handle))
    }
}

/// Modifies monitored items on a subscription by sending a [`ModifyMonitoredItemsRequest`] to the server.
///
/// See OPC UA Part 4 - Services 5.12.3 for complete description of the service and error responses.
pub struct ModifyMonitoredItems {
    subscription_id: u32,
    timestamps_to_return: TimestampsToReturn,
    items_to_modify: Option<Decoded<Vec<MonitoredItemModifyRequest>>>,
    deadline: Option<Instant>,

    header: RequestHeaderBuilder,
}

builder_base!(ModifyMonitoredItems);

impl ModifyMonitoredItems {
    /// Construct a new call to the `ModifyMonitoredItems` service.
    pub fn new(subscription_id: u32, session: &Session) -> Self {
        Self {
            subscription_id,
            timestamps_to_return: TimestampsToReturn::Neither,
            items_to_modify: None,
            deadline: None,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `ModifyMonitoredItems` service, setting header parameters manually.
    pub fn new_manual(
        subscription_id: u32,
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_id,
            timestamps_to_return: TimestampsToReturn::Neither,
            items_to_modify: None,
            deadline: None,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// An enumeration that specifies the timestamp Attributes to be transmitted for each MonitoredItem.
    pub fn timestamps_to_return(mut self, timestamps_to_return: TimestampsToReturn) -> Self {
        self.timestamps_to_return = timestamps_to_return;
        self
    }

    /// Set the monitored items to modify, overwriting any that were added previously.
    pub fn items_to_modify(
        mut self,
        items_to_modify: Decoded<Vec<MonitoredItemModifyRequest>>,
    ) -> Self {
        self.items_to_modify = Some(items_to_modify);
        self
    }

    /// Bound input preparation, security renewal, queueing and I/O by one original deadline.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.header.header.timeout_hint = remaining
            .as_millis()
            .saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ))
            .min(u128::from(u32::MAX)) as u32;
        self.deadline = Some(deadline);
        self
    }
}

impl UARequest for ModifyMonitoredItems {
    type Out = ModifyMonitoredItemsResponse;

    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let deadline = self
                .deadline
                .or_else(|| Instant::now().checked_add(self.header.timeout))
                .filter(|deadline| *deadline > Instant::now())
                .ok_or(StatusCode::BadTimeout)?;
            if self.subscription_id == 0 {
                return Err(Error::from(StatusCode::BadInvalidArgument));
            }
            let mut values = self
                .items_to_modify
                .filter(|values| !values.is_empty())
                .ok_or(StatusCode::BadNothingToDo)?;
            let budget = channel
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                values.allocation_budget(),
                &budget,
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Item request belongs to another allocation domain",
                ));
            }
            let count = values.len();
            values.reserve_array::<ModifyMonitoredItemsRequest>(1)?;
            let request = values.map(|values| ModifyMonitoredItemsRequest {
                request_header: self.header.header,
                subscription_id: self.subscription_id,
                timestamps_to_return: self.timestamps_to_return,
                items_to_modify: Some(values),
            });
            let response = channel
                .send_admitted_until(request.map(Into::into), deadline)
                .await?;
            response
                .try_map(|response| {
                    if let ResponseMessage::ModifyMonitoredItems(response) = response {
                        process_service_result(&response.response_header)?;
                        if response.results.as_ref().map_or(0, Vec::len) != count {
                            return Err(StatusCode::BadUnexpectedError);
                        }
                        Ok(*response)
                    } else {
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: Error| error.with_request_handle(request_handle))
    }
}

#[derive(Clone)]
/// Sets the monitoring mode on one or more monitored items by sending a [`SetMonitoringModeRequest`]
/// to the server.
///
/// See OPC UA Part 4 - Services 5.12.4 for complete description of the service and error responses.
pub struct SetMonitoringMode {
    subscription_id: u32,
    monitoring_mode: MonitoringMode,
    monitored_item_ids: Vec<u32>,

    header: RequestHeaderBuilder,
}

builder_base!(SetMonitoringMode);

impl SetMonitoringMode {
    /// Construct a new call to the `SetMonitoringMode` service.
    pub fn new(subscription_id: u32, monitoring_mode: MonitoringMode, session: &Session) -> Self {
        Self {
            subscription_id,
            monitored_item_ids: Vec::new(),
            monitoring_mode,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `SetMonitoringMode` service, setting header parameters manually.
    pub fn new_manual(
        subscription_id: u32,
        monitoring_mode: MonitoringMode,
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_id,
            monitored_item_ids: Vec::new(),
            monitoring_mode,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// Set the monitored items to modify, overwriting any that were added previously.
    pub fn monitored_item_ids(mut self, monitored_item_ids: Vec<u32>) -> Self {
        self.monitored_item_ids = monitored_item_ids;
        self
    }

    /// Add a monitored item to modify.
    pub fn item(mut self, item: u32) -> Self {
        self.monitored_item_ids.push(item);
        self
    }
}

impl UARequest for SetMonitoringMode {
    type Out = SetMonitoringModeResponse;

    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            builder_debug!(
                self,
                "set_monitoring_mode, for subscription {}, {} items",
                self.subscription_id,
                self.monitored_item_ids.len()
            );
            if self.subscription_id == 0 {
                builder_error!(self, "set_monitoring_mode, subscription id 0 is invalid");
                return Err(StatusCode::BadInvalidArgument.into());
            }
            if self.monitored_item_ids.is_empty() {
                builder_error!(self, "set_monitoring_mode, called with no items to modify");
                return Err(StatusCode::BadNothingToDo.into());
            }

            let num_items = self.monitored_item_ids.len();
            let request = SetMonitoringModeRequest {
                request_header: self.header.header,
                subscription_id: self.subscription_id,
                monitoring_mode: self.monitoring_mode,
                monitored_item_ids: Some(self.monitored_item_ids),
            };
            let response = channel.send(request, self.header.timeout).await?;
            response
                .try_map(|response| {
                    if let ResponseMessage::SetMonitoringMode(response) = response {
                        let Some(results) = &response.results else {
                            builder_error!(self, "set_monitoring_mode, got empty response");
                            return Err(StatusCode::BadUnexpectedError);
                        };
                        if results.len() != num_items {
                            builder_error!(
                        self,
                        "set_monitoring_mode, unexpected number of results. Expected {}, got {}",
                        num_items,
                        results.len()
                    );
                            return Err(StatusCode::BadUnexpectedError);
                        }

                        Ok(*response)
                    } else {
                        builder_error!(self, "set_monitoring_mode failed {:?}", response);
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

/// Sets a monitored item so it becomes the trigger that causes other monitored items to send
/// change events in the same update. Sends a [`SetTriggeringRequest`] to the server.
/// Note that `items_to_remove` is applied before `items_to_add`.
///
/// See OPC UA Part 4 - Services 5.12.5 for complete description of the service and error responses.
pub struct SetTriggering {
    subscription_id: u32,
    triggering_item_id: u32,
    links_to_add: Option<Decoded<Vec<u32>>>,
    links_to_remove: Option<Decoded<Vec<u32>>>,

    deadline: Option<Instant>,
    header: RequestHeaderBuilder,
}

builder_base!(SetTriggering);

impl SetTriggering {
    /// Construct a new call to the `SetTriggering` service.
    pub fn new(subscription_id: u32, triggering_item_id: u32, session: &Session) -> Self {
        Self {
            subscription_id,
            triggering_item_id,
            links_to_add: None,
            links_to_remove: None,
            deadline: None,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `SetTriggering` service, setting header parameters manually.
    pub fn new_manual(
        subscription_id: u32,
        triggering_item_id: u32,
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_id,
            triggering_item_id,
            links_to_add: None,
            links_to_remove: None,
            deadline: None,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// Transfer the original admitted array of server-assigned trigger targets.
    pub fn links_to_add(mut self, links: Decoded<Vec<u32>>) -> Self {
        self.links_to_add = Some(links);
        self
    }

    /// Transfer the original admitted array of server-assigned targets to remove.
    pub fn links_to_remove(mut self, links: Decoded<Vec<u32>>) -> Self {
        self.links_to_remove = Some(links);
        self
    }

    /// Retain one original finite deadline through preparation, renewal, queueing and I/O.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.header.header.timeout_hint = remaining
            .as_millis()
            .saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ))
            .min(u128::from(u32::MAX)) as u32;
        self.deadline = Some(deadline);
        self
    }
}

impl UARequest for SetTriggering {
    type Out = SetTriggeringResponse;
    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let deadline = self
                .deadline
                .or_else(|| Instant::now().checked_add(self.header.timeout))
                .filter(|deadline| *deadline > Instant::now())
                .ok_or(StatusCode::BadTimeout)?;
            if self.subscription_id == 0 || self.triggering_item_id == 0 {
                return Err(Error::from(StatusCode::BadInvalidArgument));
            }
            let budget = channel
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            let mut adds = self
                .links_to_add
                .unwrap_or_else(|| DecodeScope::new(&budget).finish(Vec::new()));
            let removes = self
                .links_to_remove
                .unwrap_or_else(|| DecodeScope::new(&budget).finish(Vec::new()));
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                adds.allocation_budget(),
                &budget,
            ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                removes.allocation_budget(),
                &budget,
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Trigger arrays belong to another original domain",
                ));
            }
            let add_count = adds.len();
            let remove_count = removes.len();
            if add_count == 0 && remove_count == 0 {
                return Err(Error::from(StatusCode::BadNothingToDo));
            }
            adds.reserve_array::<SetTriggeringRequest>(1)?;
            let request = adds.merge(removes, |adds, removes| SetTriggeringRequest {
                request_header: self.header.header,
                subscription_id: self.subscription_id,
                triggering_item_id: self.triggering_item_id,
                links_to_add: if adds.is_empty() { None } else { Some(adds) },
                links_to_remove: if removes.is_empty() {
                    None
                } else {
                    Some(removes)
                },
            })?;
            let response = channel
                .send_admitted_until(request.map(Into::into), deadline)
                .await?;
            response
                .try_map(|response| {
                    if let ResponseMessage::SetTriggering(response) = response {
                        process_service_result(&response.response_header)?;
                        if response.add_results.as_ref().map_or(0, Vec::len) != add_count
                            || response.remove_results.as_ref().map_or(0, Vec::len) != remove_count
                        {
                            return Err(StatusCode::BadUnexpectedError);
                        }
                        Ok(*response)
                    } else {
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: Error| error.with_request_handle(request_handle))
    }
}

/// Deletes monitored items from a subscription by sending a [`DeleteMonitoredItemsRequest`] to the server.
///
/// See OPC UA Part 4 - Services 5.12.6 for complete description of the service and error responses.
pub struct DeleteMonitoredItems {
    subscription_id: u32,
    items_to_delete: Option<Decoded<Vec<u32>>>,
    deadline: Option<Instant>,

    header: RequestHeaderBuilder,
}

builder_base!(DeleteMonitoredItems);

impl DeleteMonitoredItems {
    /// Construct a new call to the `DeleteMonitoredItems` service.
    pub fn new(subscription_id: u32, session: &Session) -> Self {
        Self {
            subscription_id,
            items_to_delete: None,
            deadline: None,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `DeleteMonitoredItems` service, setting header parameters manually.
    pub fn new_manual(
        subscription_id: u32,
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            subscription_id,
            items_to_delete: None,
            deadline: None,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// Set the items to delete, overwriting any that were added previously.
    pub fn items_to_delete(mut self, items_to_delete: Decoded<Vec<u32>>) -> Self {
        self.items_to_delete = Some(items_to_delete);
        self
    }

    /// Bound input preparation, security renewal, queueing and I/O by one original deadline.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.header.header.timeout_hint = remaining
            .as_millis()
            .saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ))
            .min(u128::from(u32::MAX)) as u32;
        self.deadline = Some(deadline);
        self
    }
}

impl UARequest for DeleteMonitoredItems {
    type Out = DeleteMonitoredItemsResponse;

    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let deadline = self
                .deadline
                .or_else(|| Instant::now().checked_add(self.header.timeout))
                .filter(|deadline| *deadline > Instant::now())
                .ok_or(StatusCode::BadTimeout)?;
            if self.subscription_id == 0 {
                return Err(Error::from(StatusCode::BadInvalidArgument));
            }
            let mut values = self
                .items_to_delete
                .filter(|values| !values.is_empty())
                .ok_or(StatusCode::BadNothingToDo)?;
            let budget = channel
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                values.allocation_budget(),
                &budget,
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Item request belongs to another allocation domain",
                ));
            }
            let count = values.len();
            values.reserve_array::<DeleteMonitoredItemsRequest>(1)?;
            let request = values.map(|values| DeleteMonitoredItemsRequest {
                request_header: self.header.header,
                subscription_id: self.subscription_id,
                monitored_item_ids: Some(values),
            });
            let response = channel
                .send_admitted_until(request.map(Into::into), deadline)
                .await?;
            response
                .try_map(|response| {
                    if let ResponseMessage::DeleteMonitoredItems(response) = response {
                        process_service_result(&response.response_header)?;
                        if response.results.as_ref().map_or(0, Vec::len) != count {
                            return Err(StatusCode::BadUnexpectedError);
                        }
                        Ok(*response)
                    } else {
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: Error| error.with_request_handle(request_handle))
    }
}

impl Session {
    /// Register a subscription created on this server session under its actual original cache authority.
    /// Missing session credentials are refused before any resident publication or application capture transfer.
    pub fn install_subscription(&self, subscription: Subscription) -> Result<(), Error> {
        if self.channel.server_session().is_none() {
            return Err(Error::new(
                StatusCode::BadSessionIdInvalid,
                "Subscription registration requires the original server session",
            ));
        }
        SubscriptionState::install(&self.subscription_state, subscription)
    }

    /// Get the internal state of subscriptions registered on the session.
    pub fn subscription_state(&self) -> &Mutex<SubscriptionState> {
        &self.subscription_state
    }

    /// Trigger a publish to fire immediately.
    pub fn trigger_publish_now(&self) {
        self.publication.request_publish(Instant::now());
    }

    /// Send a session-bound subscription request and retain its callback only
    /// after the exact response has been validated. The builder owns timing and
    /// requested parameters; no alternate subscription construction path exists.
    pub async fn create_subscription(
        &self,
        request: CreateSubscription,
        callback: SubscriptionCallback,
    ) -> Result<u32, Error> {
        self.subscription_state.lock().ensure_available()?;
        let callback_budget = self.encoding_context().read().allocation_budget().clone();
        if !callback.is_admitted_by(&callback_budget) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Subscription callback is not owned by this client domain",
            ));
        }
        if request.header.session_id != self.session_id() {
            return Err(StatusCode::BadSessionIdInvalid.into());
        }
        let max_notifications = request.max_notifications_per_publish;
        let priority = request.priority;
        let publishing_enabled = request.publishing_enabled;
        let response = request.send(&self.channel).await?;
        if response.subscription_id == 0 {
            return Err(StatusCode::BadUnexpectedError.into());
        }
        let revision = SubscriptionRevision::try_from((
            response.revised_publishing_interval,
            response.revised_lifetime_count,
            response.revised_max_keep_alive_count,
        ))?;
        revision.ensure_schedulable(Instant::now())?;
        let subscription = Subscription::new(
            response.subscription_id,
            revision.publishing_interval,
            revision.lifetime_count,
            revision.max_keep_alive_count,
            max_notifications,
            priority,
            publishing_enabled,
            callback,
        );
        self.install_subscription(subscription)?;
        self.trigger_publish_now();
        Ok(response.subscription_id)
    }

    fn subscription_exists(&self, subscription_id: u32) -> bool {
        let subscription_state = trace_lock!(self.subscription_state);
        subscription_state.subscription_exists(subscription_id)
    }

    /// Modifies a subscription by sending a [`ModifySubscriptionRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.13.3 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `subscription_id` - subscription identifier returned from `create_subscription`.
    /// * `publishing_interval` - The requested publishing interval defines the cyclic rate that
    ///   the Subscription is being requested to return Notifications to the Client. This interval
    ///   is expressed in milliseconds. This interval is represented by the publishing timer in the
    ///   Subscription state table. The negotiated value for this parameter returned in the
    ///   response is used as the default sampling interval for MonitoredItems assigned to this
    ///   Subscription. If the requested value is 0 or negative, the server shall revise with the
    ///   fastest supported publishing interval in milliseconds.
    /// * `lifetime_count` - Requested lifetime count. The lifetime count shall be a minimum of
    ///   three times the keep keep-alive count. When the publishing timer has expired this
    ///   number of times without a Publish request being available to send a NotificationMessage,
    ///   then the Subscription shall be deleted by the Server.
    /// * `max_keep_alive_count` - Requested maximum keep-alive count. When the publishing timer has
    ///   expired this number of times without requiring any NotificationMessage to be sent, the
    ///   Subscription sends a keep-alive Message to the Client. The negotiated value for this
    ///   parameter is returned in the response. If the requested value is 0, the server shall
    ///   revise with the smallest supported keep-alive count.
    /// * `max_notifications_per_publish` - The maximum number of notifications that the Client
    ///   wishes to receive in a single Publish response. A value of zero indicates that there is
    ///   no limit. The number of notifications per Publish is the sum of monitoredItems in
    ///   the DataChangeNotification and events in the EventNotificationList.
    /// * `priority` - Indicates the relative priority of the Subscription. When more than one
    ///   Subscription needs to send Notifications, the Server should de-queue a Publish request
    ///   to the Subscription with the highest priority number. For Subscriptions with equal
    ///   priority the Server should de-queue Publish requests in a round-robin fashion.
    ///   A Client that does not require special priority settings should set this value to zero.
    ///
    /// # Returns
    ///
    /// * `Ok(())` - Success
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn modify_subscription(
        &self,
        subscription_id: u32,
        publishing_interval: Duration,
        lifetime_count: u32,
        max_keep_alive_count: u32,
        max_notifications_per_publish: u32,
        priority: u8,
    ) -> Result<(), Error> {
        self.subscription_state.lock().ensure_available()?;
        if !self.subscription_exists(subscription_id) {
            session_error!(self, "modify_subscription, subscription id does not exist");
            return Err(StatusCode::BadInvalidArgument.into());
        }

        let response = ModifySubscription::new(subscription_id, self)
            .publishing_interval(publishing_interval)
            .max_lifetime_count(lifetime_count)
            .max_keep_alive_count(max_keep_alive_count)
            .max_notifications_per_publish(max_notifications_per_publish)
            .priority(priority)
            .send(&self.channel)
            .await?;

        {
            let mut subscription_state = trace_lock!(self.subscription_state);
            let revision = SubscriptionRevision::try_from((
                response.revised_publishing_interval,
                response.revised_lifetime_count,
                response.revised_max_keep_alive_count,
            ))?;
            subscription_state.modify_subscription(
                subscription_id,
                revision,
                max_notifications_per_publish,
                priority,
            )?;
        }

        Ok(())
    }

    /// Changes the publishing mode of subscriptions by sending a [`SetPublishingModeRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.13.4 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `subscription_ids` - one or more subscription identifiers.
    /// * `publishing_enabled` - A boolean parameter with the following values - `true` publishing
    ///   is enabled for the Subscriptions, `false`, publishing is disabled for the Subscriptions.
    ///
    /// # Returns
    ///
    /// * `Ok(Vec<StatusCode>)` - Service return code for the action for each id, `Good` or `BadSubscriptionIdInvalid`
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn set_publishing_mode(
        &self,
        subscription_ids: &[u32],
        publishing_enabled: bool,
    ) -> Result<Decoded<Vec<StatusCode>>, Error> {
        self.subscription_state.lock().ensure_available()?;
        let results = SetPublishingMode::new(publishing_enabled, self)
            .subscription_ids(subscription_ids.to_vec())
            .send(&self.channel)
            .await?
            .map(|response| response.results.unwrap_or_default());

        {
            // Update all subscriptions where the returned status is good.
            let mut subscription_state = trace_lock!(self.subscription_state);
            let ids = subscription_ids
                .iter()
                .zip(results.iter())
                .filter(|(_, s)| s.is_good())
                .map(|(v, _)| *v)
                .collect::<Vec<_>>();
            subscription_state.set_publishing_mode(&ids, publishing_enabled)?;
        }

        if publishing_enabled {
            self.trigger_publish_now();
        }
        Ok(results)
    }

    /// Transfers Subscriptions and their MonitoredItems from one Session to another. For example,
    /// a Client may need to reopen a Session and then transfer its Subscriptions to that Session.
    /// It may also be used by one Client to take over a Subscription from another Client by
    /// transferring the Subscription to its Session.
    ///
    /// Note that if you call this manually, you will need to register the
    /// subscriptions in the subscription state ([`Session::subscription_state`]) in order to
    /// receive notifications.
    ///
    /// See OPC UA Part 4 - Services 5.13.7 for complete description of the service and error responses.
    ///
    /// * `subscription_ids` - one or more subscription identifiers.
    /// * `send_initial_values` - A boolean parameter with the following values - `true` the first
    ///   publish response shall contain the current values of all monitored items in the subscription,
    ///   `false`, the first publish response shall contain only the value changes since the last
    ///   publish response was sent.
    ///
    /// # Returns
    ///
    /// * `Ok(Vec<TransferResult>)` - The [`TransferResult`] for each transfer subscription.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn transfer_subscriptions(
        &self,
        subscription_ids: &[u32],
        send_initial_values: bool,
    ) -> Result<Decoded<Vec<TransferResult>>, Error> {
        self.subscription_state.lock().ensure_available()?;
        let deadline = Instant::now()
            .checked_add(self.request_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        let budget = self.encoding_context().read().allocation_budget().clone();
        let scope = DecodeScope::new(&budget);
        let mut ids = scope.vector::<u32>(subscription_ids.len())?;
        ids.extend_from_slice(subscription_ids);
        let r = TransferSubscriptions::new(self)
            .send_initial_values(send_initial_values)
            .subscription_ids(scope.finish(ids))
            .deadline(deadline)
            .send(&self.channel)
            .await?
            .map(|response| response.results.unwrap_or_default());

        {
            let mut state = self.subscription_state.lock();
            state.ensure_available()?;
            state.acknowledgements.transferred(subscription_ids, &r)?;
        }
        self.trigger_publish_now();

        Ok(r)
    }

    /// Deletes a subscription by sending a [`DeleteSubscriptionsRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.13.8 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `subscription_id` - subscription identifier returned from `create_subscription`.
    ///
    /// # Returns
    ///
    /// * `Ok(StatusCode)` - Service return code for the delete action, `Good` or `BadSubscriptionIdInvalid`
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn delete_subscription(&self, subscription_id: u32) -> Result<StatusCode, Error> {
        if subscription_id == 0 {
            session_error!(self, "delete_subscription, subscription id 0 is invalid");
            Err(StatusCode::BadInvalidArgument.into())
        } else if !self.subscription_exists(subscription_id) {
            session_error!(
                self,
                "delete_subscription, subscription id {} does not exist",
                subscription_id
            );
            Err(StatusCode::BadInvalidArgument.into())
        } else {
            let result = self.delete_subscriptions(&[subscription_id]).await?;
            Ok(result[0])
        }
    }

    /// Deletes subscriptions by sending a [`DeleteSubscriptionsRequest`] to the server with the list
    /// of subscriptions to delete.
    ///
    /// See OPC UA Part 4 - Services 5.13.8 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `subscription_ids` - List of subscription identifiers to delete.
    ///
    /// # Returns
    ///
    /// * `Ok(Vec<StatusCode>)` - List of result for delete action on each id, `Good` or `BadSubscriptionIdInvalid`
    ///   The size and order of the list matches the size and order of the input.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn delete_subscriptions(
        &self,
        subscription_ids: &[u32],
    ) -> Result<Decoded<Vec<StatusCode>>, Error> {
        self.subscription_state.lock().ensure_available()?;
        self.subscription_state.lock().ensure_available()?;
        let deadline = Instant::now()
            .checked_add(self.request_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        let budget = self.encoding_context().read().allocation_budget().clone();
        let scope = DecodeScope::new(&budget);
        let mut ids = scope.vector::<u32>(subscription_ids.len())?;
        ids.extend_from_slice(subscription_ids);
        let result = DeleteSubscriptions::new(self)
            .subscription_ids(scope.finish(ids))
            .deadline(deadline)
            .send(&self.channel)
            .await?
            .map(|response| response.results.unwrap_or_default());
        let retired_scope = DecodeScope::new(&budget);
        let mut retired = retired_scope.vector::<Subscription>(subscription_ids.len())?;
        {
            let mut state = self.subscription_state.lock();
            state.ensure_available()?;
            for (id, status) in subscription_ids.iter().zip(result.iter()) {
                if status.is_good() {
                    if let Some(subscription) = state.delete_subscription(*id) {
                        retired.push(subscription);
                    }
                }
            }
        }
        // Application callback captures retire only after the original cache lock is released.
        drop(retired_scope.finish(retired));

        Ok(result)
    }

    /// Creates monitored items on a subscription by sending a [`CreateMonitoredItemsRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.12.2 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `request` - Parameters bound to this exact session, including the original
    ///   deadline, subscription ID, timestamps policy and monitored item list.
    ///
    /// # Returns
    ///
    /// * `Ok(Vec<MonitoredItemCreateResult>)` - A list of [`MonitoredItemCreateResult`] corresponding to the items to create.
    ///   The size and order of the list matches the size and order of the `items_to_create` request parameter.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn create_monitored_items(
        &self,
        mut request: CreateMonitoredItems<'_>,
    ) -> Result<Decoded<Vec<CreatedMonitoredItem>>, Error> {
        self.subscription_state.lock().ensure_available()?;
        if !std::ptr::eq(request.handle, &self.monitored_item_handle)
            || request.header.session_id != self.session_id()
        {
            return Err(StatusCode::BadSessionIdInvalid.into());
        }
        let subscription_id = request.subscription_id;
        {
            let state = trace_lock!(self.subscription_state);
            if !state.subscription_exists(subscription_id) {
                session_error!(
                    self,
                    "create_monitored_items, subscription id {} does not exist",
                    subscription_id
                );
                return Err(StatusCode::BadSubscriptionIdInvalid.into());
            }
        }

        let deadline = request
            .deadline
            .or_else(|| Instant::now().checked_add(request.header.timeout))
            .filter(|deadline| *deadline > Instant::now())
            .ok_or(StatusCode::BadTimeout)?;
        let budget = self.encoding_context().read().allocation_budget().clone();
        let items = request
            .items_to_create
            .take()
            .filter(|items| !items.is_empty())
            .ok_or(StatusCode::BadNothingToDo)?;
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            items.allocation_budget(),
            &budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Managed creation input belongs to another domain",
            ));
        }
        let items = items.map(|mut items| {
            for item in &mut items {
                if item.requested_parameters.client_handle == 0 {
                    item.requested_parameters.client_handle = self.monitored_item_handle.next();
                }
            }
            items
        });
        let pre_insert = PreInsertMonitoredItems::new(
            &self.subscription_state,
            subscription_id,
            &items,
            &budget,
        )?;
        request.items_to_create = Some(items);
        request = request.deadline(deadline);

        let result = request.send(&self.channel).await?;

        // Set the items in our internal state
        pre_insert.finish(&result.results)?;

        Ok(result.map(|result| result.results))
    }

    /// Modifies monitored items on a subscription by sending a [`ModifyMonitoredItemsRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.12.3 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `subscription_id` - The Server-assigned identifier for the Subscription that will report Notifications for this MonitoredItem.
    /// * `timestamps_to_return` - An enumeration that specifies the timestamp Attributes to be transmitted for each MonitoredItem.
    /// * `items_to_modify` - The list of [`MonitoredItemModifyRequest`] to modify.
    ///
    /// # Returns
    ///
    /// * `Ok(Vec<MonitoredItemModifyResult>)` - A list of [`MonitoredItemModifyResult`] corresponding to the MonitoredItems to modify.
    ///   The size and order of the list matches the size and order of the `items_to_modify` request parameter.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn modify_monitored_items(
        &self,
        subscription_id: u32,
        timestamps_to_return: TimestampsToReturn,
        items_to_modify: &[MonitoredItemModifyRequest],
    ) -> Result<Decoded<Vec<MonitoredItemModifyResult>>, Error> {
        self.subscription_state.lock().ensure_available()?;
        {
            let state = trace_lock!(self.subscription_state);
            if !state.subscription_exists(subscription_id) {
                session_error!(
                    self,
                    "modify_monitored_items, subscription id {} does not exist",
                    subscription_id
                );
                return Err(StatusCode::BadSubscriptionIdInvalid.into());
            }
        }
        let deadline = Instant::now()
            .checked_add(self.request_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        let budget = self.encoding_context().read().allocation_budget().clone();
        let staging = DecodeScope::new(&budget);
        let mut snapshots =
            StagedVec::<ItemModificationSnapshot>::new(&staging, items_to_modify.len())?;
        snapshots.reserve(items_to_modify.len())?;
        {
            self.subscription_state.lock().snapshot_item_modifications(
                subscription_id,
                items_to_modify,
                &mut snapshots,
            )?;
        }
        let scope = DecodeScope::new(&budget);
        let mut values = scope.vector::<MonitoredItemModifyRequest>(items_to_modify.len())?;
        for item in items_to_modify {
            values.push(item.try_clone(&scope)?);
        }
        let results = ModifyMonitoredItems::new(subscription_id, self)
            .timestamps_to_return(timestamps_to_return)
            .items_to_modify(scope.finish(values))
            .deadline(deadline)
            .send(&self.channel)
            .await?
            .map(|response| response.results.unwrap_or_default());
        if results.iter().any(|result| {
            result.status_code.is_good()
                && (!result.revised_sampling_interval.is_finite()
                    || result.revised_sampling_interval < 0.0
                    || result.revised_queue_size == 0)
        }) {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Invalid corresponding monitored-item revisions",
            ));
        }
        let mut prepared =
            StagedVec::<PreparedItemModification>::new(&staging, snapshots.as_slice().len())?;
        prepared.reserve(snapshots.as_slice().len())?;
        for snapshot in snapshots {
            let request = &items_to_modify[snapshot.index];
            let result = &results[snapshot.index];
            if !result.status_code.is_good() {
                continue;
            }
            prepared.push_with(|| {
                Ok(PreparedItemModification {
                    id: snapshot.id,
                    client_handle: request.requested_parameters.client_handle,
                    discard_oldest: request.requested_parameters.discard_oldest,
                    sampling_interval: result.revised_sampling_interval,
                    queue_size: result.revised_queue_size as usize,
                    replacement: ItemProperties::build(
                        &snapshot.properties.item_to_monitor,
                        &request.requested_parameters.filter,
                        &result.filter_result,
                        &budget,
                    )?,
                    expected: snapshot.properties,
                })
            })?;
        }
        prepared.as_mut().sort_unstable_by_key(|item| item.id);
        let mut handles = staging.vector::<u32>(prepared.as_slice().len())?;
        handles.extend(prepared.as_slice().iter().map(|item| item.client_handle));
        handles.sort_unstable();
        if prepared
            .as_slice()
            .windows(2)
            .any(|items| items[0].id == items[1].id)
            || handles.windows(2).any(|handles| handles[0] == handles[1])
        {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Conflicting accepted monitored-item revisions",
            ));
        }
        {
            self.subscription_state
                .lock()
                .commit_item_modifications(subscription_id, prepared.as_mut())?;
        }
        // Replaced payloads and the identity snapshots retire after releasing the cache mutex.
        drop(prepared);

        Ok(results)
    }

    /// Sets the monitoring mode on one or more monitored items by sending a [`SetMonitoringModeRequest`]
    /// to the server.
    ///
    /// See OPC UA Part 4 - Services 5.12.4 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `subscription_id` - the subscription identifier containing the monitored items to be modified.
    /// * `monitoring_mode` - the monitored mode to apply to the monitored items
    /// * `monitored_item_ids` - the monitored items to be modified
    ///
    /// # Returns
    ///
    /// * `Ok(Vec<StatusCode>)` - Individual result for each monitored item.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn set_monitoring_mode(
        &self,
        subscription_id: u32,
        monitoring_mode: MonitoringMode,
        monitored_item_ids: &[u32],
    ) -> Result<Decoded<Vec<StatusCode>>, Error> {
        self.subscription_state.lock().ensure_available()?;
        {
            let state = trace_lock!(self.subscription_state);
            if !state.subscription_exists(subscription_id) {
                session_error!(
                    self,
                    "set_monitoring_mode, subscription id {} does not exist",
                    subscription_id
                );
                return Err(StatusCode::BadSubscriptionIdInvalid.into());
            }
        }
        let results = SetMonitoringMode::new(subscription_id, monitoring_mode, self)
            .monitored_item_ids(monitored_item_ids.to_vec())
            .send(&self.channel)
            .await?
            .map(|response| response.results.unwrap_or_default());

        let ok_ids: Vec<_> = monitored_item_ids
            .iter()
            .zip(results.iter())
            .filter(|(_, s)| s.is_good())
            .map(|(v, _)| *v)
            .collect();
        {
            let mut subscription_state = trace_lock!(self.subscription_state);
            subscription_state.set_monitoring_mode(subscription_id, &ok_ids, monitoring_mode)?;
        }

        Ok(results)
    }

    /// Sets a monitored item so it becomes the trigger that causes other monitored items to send
    /// change events in the same update. Sends a [`SetTriggeringRequest`] to the server.
    /// Note that `items_to_remove` is applied before `items_to_add`.
    ///
    /// See OPC UA Part 4 - Services 5.12.5 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `subscription_id` - the subscription identifier containing the monitored item to be used as the trigger.
    /// * `monitored_item_id` - the monitored item that is the trigger.
    /// * `links_to_add` - zero or more items to be added to the monitored item's triggering list.
    /// * `items_to_remove` - zero or more items to be removed from the monitored item's triggering list.
    ///
    /// # Returns
    ///
    /// * `Ok((Option<Vec<StatusCode>>, Option<Vec<StatusCode>>))` - Individual result for each item added / removed for the SetTriggering call.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn set_triggering(
        &self,
        subscription_id: u32,
        triggering_item_id: u32,
        links_to_add: &[u32],
        links_to_remove: &[u32],
    ) -> Result<Decoded<(Option<Vec<StatusCode>>, Option<Vec<StatusCode>>)>, Error> {
        self.subscription_state.lock().ensure_available()?;
        {
            let state = trace_lock!(self.subscription_state);
            if !state.subscription_exists(subscription_id) {
                session_error!(
                    self,
                    "set_triggering, subscription id {} does not exist",
                    subscription_id
                );
                return Err(StatusCode::BadSubscriptionIdInvalid.into());
            }
        }
        let deadline = Instant::now()
            .checked_add(self.request_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        let budget = self.encoding_context().read().allocation_budget().clone();
        let add_scope = DecodeScope::new(&budget);
        let remove_scope = DecodeScope::new(&budget);
        let mut adds = add_scope.vector::<u32>(links_to_add.len())?;
        adds.extend_from_slice(links_to_add);
        let mut removes = remove_scope.vector::<u32>(links_to_remove.len())?;
        removes.extend_from_slice(links_to_remove);
        let response = SetTriggering::new(subscription_id, triggering_item_id, self)
            .links_to_add(add_scope.finish(adds))
            .links_to_remove(remove_scope.finish(removes))
            .deadline(deadline)
            .send(&self.channel)
            .await?;
        {
            self.subscription_state.lock().set_triggering(
                subscription_id,
                triggering_item_id,
                links_to_add,
                links_to_remove,
                response.add_results.as_deref().unwrap_or(&[]),
                response.remove_results.as_deref().unwrap_or(&[]),
            )?;
        }
        Ok(response.map(|response| (response.add_results, response.remove_results)))
    }

    /// Deletes monitored items from a subscription by sending a [`DeleteMonitoredItemsRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.12.6 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `subscription_id` - The Server-assigned identifier for the Subscription that will report Notifications for this MonitoredItem.
    /// * `items_to_delete` - List of Server-assigned ids for the MonitoredItems to be deleted.
    ///
    /// # Returns
    ///
    /// * `Ok(Vec<StatusCode>)` - List of StatusCodes for the MonitoredItems to delete. The size and
    ///   order of the list matches the size and order of the `items_to_delete` request parameter.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn delete_monitored_items(
        &self,
        subscription_id: u32,
        items_to_delete: &[u32],
    ) -> Result<Decoded<Vec<StatusCode>>, Error> {
        self.subscription_state.lock().ensure_available()?;
        {
            let state = trace_lock!(self.subscription_state);
            if !state.subscription_exists(subscription_id) {
                session_error!(
                    self,
                    "delete_monitored_items, subscription id {} does not exist",
                    subscription_id
                );
                return Err(StatusCode::BadSubscriptionIdInvalid.into());
            }
        }
        let deadline = Instant::now()
            .checked_add(self.request_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        let budget = self.encoding_context().read().allocation_budget().clone();
        let scope = DecodeScope::new(&budget);
        let mut ids = scope.vector::<u32>(items_to_delete.len())?;
        ids.extend_from_slice(items_to_delete);
        let response = DeleteMonitoredItems::new(subscription_id, self)
            .items_to_delete(scope.finish(ids))
            .deadline(deadline)
            .send(&self.channel)
            .await?
            .map(|response| response.results.unwrap_or_default());
        let retired_scope = DecodeScope::new(&budget);
        let mut retired = retired_scope.vector::<super::MonitoredItem>(items_to_delete.len())?;
        {
            let mut state = self.subscription_state.lock();
            state.delete_monitored_items(
                subscription_id,
                items_to_delete,
                &response,
                &mut retired,
            )?;
        }
        drop(retired_scope.finish(retired));

        Ok(response)
    }

    pub(crate) fn next_publish_time(&self, set_last_publish: bool) -> Option<Instant> {
        let mut subscription_state = trace_lock!(self.subscription_state);
        if set_last_publish {
            subscription_state.set_last_publish();
        }
        subscription_state.next_publish_time()
    }

    /// Send a publish request, returning `true` if the session should send a new request
    /// immediately.
    pub(crate) async fn publish(&self) -> Result<bool, Error> {
        self.subscription_state.lock().ensure_available()?;
        let deadline = Instant::now()
            .checked_add(self.publish_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        let snapshot = { self.subscription_state.lock().acknowledgements.snapshot()? };
        let acks = snapshot.request_values()?;
        // Pending records remain in their owner if this observer is cancelled or the request fails.
        let response = Publish::new(self)
            .acks(acks)
            .deadline(deadline)
            .send(&self.channel)
            .await?;
        let dispatch = {
            let mut state = self.subscription_state.lock();
            state.ensure_available()?;
            state
                .acknowledgements
                .commit(&snapshot, response.results.as_deref().unwrap_or(&[]))?;
            state.prepare_notification(
                response.subscription_id,
                &response.notification_message,
                response
                    .available_sequence_numbers
                    .as_deref()
                    .unwrap_or(&[]),
            )?
        };
        if let Some(dispatch) = dispatch {
            dispatch.dispatch(&response.notification_message);
        }
        Ok(response.more_notifications)
    }

    /// Send a request to re-publish an unacknowledged notification message from the server.
    ///
    /// If this succeeds, the session will automatically acknowledge the notification in the next publish request.
    ///
    /// # Arguments
    ///
    /// * `subscription_id` - The Server-assigned identifier for the Subscription to republish from.
    /// * `sequence_number` - Sequence number to re-publish.
    ///
    /// # Returns
    ///
    /// * `Ok(NotificationMessage)` - Re-published notification message.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn republish(
        &self,
        subscription_id: u32,
        sequence_number: u32,
    ) -> Result<Decoded<NotificationMessage>, Error> {
        self.subscription_state.lock().ensure_available()?;
        let deadline = Instant::now()
            .checked_add(self.request_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        let res = Republish::new(subscription_id, sequence_number, self)
            .deadline(deadline)
            .send(&self.channel)
            .await?;

        {
            let mut lck = trace_lock!(self.subscription_state);
            lck.ensure_available()?;
            lck.acknowledgements
                .insert(subscription_id, sequence_number)?;
        }

        Ok(res.map(|res| res.notification_message))
    }
}
