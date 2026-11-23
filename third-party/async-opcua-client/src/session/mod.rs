use crate::lifecycle::{SessionCloseError, SessionDropGuard, SessionLifecycle};
use opcua_types::admission::shared::SharedDecoded;
mod client;
mod connect;
mod connection;
mod event_loop;
pub(crate) mod request_builder;
mod retry;
mod services;

/// Information about the server endpoint, security policy, security mode and user identity that the session will
/// will use to establish a connection.
#[derive(Debug)]
pub struct EndpointInfo {
    /// The endpoint
    pub endpoint: SharedDecoded<EndpointDescription>,
    /// User identity token
    pub user_identity_token: IdentityToken,
    /// Preferred language locales
    pub preferred_locales: Vec<String>,
}

impl From<SharedDecoded<EndpointDescription>> for EndpointInfo {
    fn from(value: SharedDecoded<EndpointDescription>) -> Self {
        Self {
            endpoint: value,
            user_identity_token: IdentityToken::Anonymous,
            preferred_locales: Vec::new(),
        }
    }
}

impl From<(SharedDecoded<EndpointDescription>, IdentityToken)> for EndpointInfo {
    fn from(value: (SharedDecoded<EndpointDescription>, IdentityToken)) -> Self {
        Self {
            endpoint: value.0,
            user_identity_token: value.1,
            preferred_locales: Vec::new(),
        }
    }
}

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use crate::session_identity::SessionIdentity;
pub use client::Client;
pub use connect::SessionConnectMode;
pub use connection::{
    ConnectionSource, DirectConnectionSource, ReverseConnectionSource, SessionBuilder,
};
pub use event_loop::{SessionActivity, SessionEventLoop, SessionPollResult};
use opcua_core::{
    handle::AtomicHandle,
    sync::{Mutex, RwLock},
};
pub use request_builder::UARequest;
pub use retry::{DefaultRetryPolicy, RequestRetryPolicy};
use services::subscriptions::state::SubscriptionState;
pub use services::{
    attributes::{HistoryRead, HistoryReadAction, HistoryUpdate, HistoryUpdateAction, Read},
    method::Call,
    node_management::{AddNodes, AddReferences, DeleteNodes, DeleteReferences},
    session::{ActivateSession, Cancel, CloseSession, CreateSession},
    subscriptions::{
        CreateMonitoredItems, CreateSubscription, DataChangeCallback, DeleteMonitoredItems,
        DeleteSubscriptions, EventCallback, ModifyMonitoredItems, ModifySubscription,
        MonitoredItem, MonitoredItemMap, OnSubscriptionNotification,
        OnSubscriptionNotificationCore, PreInsertMonitoredItems, Publish, PublishLimits, Republish,
        SetMonitoringMode, SetPublishingMode, SetTriggering, Subscription, SubscriptionActivity,
        SubscriptionCache, SubscriptionCallbacks, SubscriptionEventLoopState,
        TransferSubscriptions,
    },
    view::{Browse, BrowseNext, RegisterNodes, TranslateBrowsePaths, UnregisterNodes},
};
use tracing::{error, info};

#[allow(unused)]
macro_rules! session_warn {
    ($session: expr, $($arg:tt)*) =>  {
        tracing::warn!("session:{} {}", $session.session_id(), format!($($arg)*));
    }
}
#[allow(unused)]
pub(crate) use session_warn;

#[allow(unused)]
macro_rules! session_error {
    ($session: expr, $($arg:tt)*) =>  {
        tracing::error!("session:{} {}", $session.session_id(), format!($($arg)*));
    }
}
#[allow(unused)]
pub(crate) use session_error;

#[allow(unused)]
macro_rules! session_debug {
    ($session: expr, $($arg:tt)*) =>  {
        tracing::debug!("session:{} {}", $session.session_id(), format!($($arg)*));
    }
}
#[allow(unused)]
pub(crate) use session_debug;

#[allow(unused)]
macro_rules! session_trace {
    ($session: expr, $($arg:tt)*) =>  {
        tracing::trace!("session:{} {}", $session.session_id(), format!($($arg)*));
    }
}
#[allow(unused)]
pub(crate) use session_trace;

use opcua_core::ResponseMessage;
use opcua_types::namespaces::NamespaceMap;
use opcua_types::{
    ApplicationDescription, ContextOwned, DecodingOptions, EndpointDescription, Error, IntegerId,
    NodeId, ReadValueId, RequestHeader, ResponseHeader, StatusCode, TimestampsToReturn, TypeLoader,
    UAString, VariableId, Variant,
};

use crate::{
    browser::Browser, transport::Connector, AsyncSecureChannel, ClientConfig, ExponentialBackoff,
};

use super::IdentityToken;

/// Process the service result, i.e. where the request "succeeded" but the response
/// contains a failure status code.
pub(crate) fn process_service_result(response_header: &ResponseHeader) -> Result<(), StatusCode> {
    if response_header.service_result.is_bad() {
        info!(
            "Received a bad service result {} from the request",
            response_header.service_result
        );
        Err(response_header.service_result)
    } else {
        Ok(())
    }
}

pub(crate) fn process_unexpected_response(response: &ResponseMessage) -> StatusCode {
    match response {
        ResponseMessage::ServiceFault(service_fault) => {
            error!(
                "Received a service fault of {} for the request",
                service_fault.response_header.service_result
            );
            service_fault.response_header.service_result
        }
        _ => {
            error!("Received an unexpected response to the request");
            StatusCode::BadUnknownResponse
        }
    }
}

static NEXT_SESSION_ID: AtomicU32 = AtomicU32::new(1);

/// An OPC-UA session. This session provides methods for all supported services that require an open session.
///
/// Note that not all servers may support all service requests and calling an unsupported API
/// may cause the connection to be dropped. Your client is expected to know the capabilities of
/// the server it is calling to avoid this.
///
pub struct Session {
    pub(super) channel: AsyncSecureChannel,
    /// Original-budget terminal authority and immutable completion outcome.
    pub(crate) lifecycle: SharedDecoded<SessionLifecycle>,
    pub(super) internal_session_id: AtomicU32,
    pub(super) session_name: UAString,
    pub(super) application_description: ApplicationDescription,
    pub(super) request_timeout: Duration,
    pub(super) publish_timeout: Duration,
    pub(super) recreate_monitored_items_chunk: usize,
    pub(super) recreate_subscriptions: bool,
    pub(super) should_reconnect: AtomicBool,
    pub(super) session_timeout: f64,
    /// Reference to the subscription cache for the client.
    pub subscription_state: Mutex<SubscriptionState>,
    /// Actual original-domain publication metadata and wakeup owner.
    pub(crate) publication: SharedDecoded<crate::publication::PublicationDemand>,
    pub(super) monitored_item_handle: AtomicHandle,
    pub(super) session_nonce_length: usize,
    decoding_options: DecodingOptions<'static>,
}

impl Session {
    /// Admit the actual shared Session and every copied identity string in the original channel domain.
    pub(crate) fn new<T: Connector + Send + Sync + 'static>(
        channel: AsyncSecureChannel,
        config: &ClientConfig,
        connector: T,
    ) -> Result<(SharedDecoded<Self>, SessionEventLoop<T>), Error> {
        let allocation_budget = channel
            .encoding_context()
            .read()
            .allocation_budget()
            .clone();
        let session = SharedDecoded::build(
            opcua_types::admission::DecodeScope::new(&allocation_budget),
            |scope| {
                let session_name = UAString::copy_from(&config.session_name, scope)?;
                let application_description = ApplicationDescription {
                    application_uri: UAString::copy_from(&config.application_uri, scope)?,
                    product_uri: UAString::copy_from(&config.product_uri, scope)?,
                    application_name: opcua_types::LocalizedText {
                        locale: UAString::copy_from("", scope)?,
                        text: UAString::copy_from(&config.application_name, scope)?,
                    },
                    application_type: opcua_types::ApplicationType::Client,
                    gateway_server_uri: UAString::null(),
                    discovery_profile_uri: UAString::null(),
                    discovery_urls: None,
                };
                let lifecycle = SessionLifecycle::new(&allocation_budget)?;
                let publication = crate::publication::PublicationDemand::new(
                    &allocation_budget,
                    config.max_pending_publish_requests,
                )?;
                let session_id = NEXT_SESSION_ID
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                        current.checked_add(1)
                    })
                    .map_err(|_| StatusCode::BadOutOfRange)?;
                let decoding_options = config.decoding_options.as_comms_decoding_options();
                Ok(Session {
                    channel,
                    lifecycle,
                    internal_session_id: AtomicU32::new(session_id),
                    session_name,
                    application_description,
                    request_timeout: config.request_timeout,
                    session_timeout: config.session_timeout as f64,
                    publish_timeout: config.publish_timeout,
                    recreate_monitored_items_chunk: config
                        .performance
                        .recreate_monitored_items_chunk,
                    recreate_subscriptions: config.recreate_subscriptions,
                    should_reconnect: AtomicBool::new(true),
                    subscription_state: Mutex::new(SubscriptionState::new(
                        config.min_publish_interval,
                        publication.clone(),
                        &allocation_budget,
                        decoding_options.max_array_length,
                    )),
                    monitored_item_handle: AtomicHandle::new(1000),
                    publication,
                    session_nonce_length: config.session_nonce_length,
                    decoding_options,
                })
            },
        )?;
        let event_loop = SessionEventLoop::new(
            session.clone(),
            config.session_retry_policy(),
            config.keep_alive_interval,
            config.max_failed_keep_alive_count,
            connector,
        );
        Ok((session, event_loop))
    }

    /// Create a request header with the default timeout.
    pub(super) fn make_request_header(&self) -> RequestHeader {
        self.channel.make_request_header(self.request_timeout)
    }

    /// Retire the local server identity and invalidate builders from the old session.
    /// Supervisors call this after joining their retired native event loop.
    /// Escaped identity observers retain admission until their final owner exits.
    pub fn retire_server_session(&self) {
        self.channel.clear_session();
        self.invalidate_requests();
    }

    /// Every builder from a retired native session must fail its local generation check.
    pub(super) fn invalidate_requests(&self) {
        self.subscription_state
            .lock()
            .acknowledgements
            .retire_session();
        self.internal_session_id.store(
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }

    /// The internal ID of the session, used to keep track of multiple sessions in the same program.
    pub fn session_id(&self) -> u32 {
        self.internal_session_id.load(Ordering::Relaxed)
    }

    /// Retain the server identity without cloning variable identifier backing.
    /// Its admission remains live through any observer that outlives this session.
    pub fn server_session(&self) -> Option<SessionIdentity> {
        self.channel.server_session()
    }

    /// Convenience method to wait for a connection to the server.
    ///
    /// You should also monitor the session event loop. If it ends, this method will never return.
    pub async fn wait_for_connection(&self) -> bool {
        self.lifecycle.wait_connected().await && self.channel.has_session()
    }

    /// Disable automatic reconnects.
    /// This will make the event loop quit the next time
    /// it disconnects for whatever reason.
    pub fn disable_reconnects(&self) {
        self.should_reconnect.store(false, Ordering::Relaxed);
    }

    /// Enable automatic reconnects.
    /// Automatically reconnecting is enabled by default.
    pub fn enable_reconnects(&self) {
        self.should_reconnect.store(true, Ordering::Relaxed);
    }

    /// Inner method for disconnect. [`Session::disconnect`] and [`Session::disconnect_without_delete_subscriptions`]
    /// are shortands for this with `delete_subscriptions` set to `false` and `true` respectively, and
    /// `disable_reconnect` set to `true`.
    pub(crate) async fn disconnect_inner(
        &self,
        delete_subscriptions: bool,
        disable_reconnect: bool,
        deadline: Instant,
    ) -> Result<(), Error> {
        if disable_reconnect {
            self.should_reconnect.store(false, Ordering::Relaxed);
        }
        let mut res = Ok(());
        if let Err(e) = self.close_session(delete_subscriptions, deadline).await {
            session_warn!(
                self,
                "Failed to close session, channel will be closed anyway: {e}"
            );
            res = Err(e);
        }
        if let Err(error) = self.channel.close_channel(deadline).await {
            if res.is_ok() {
                res = Err(error);
            }
        }

        self.lifecycle.wait_transport_stopped().await;
        if disable_reconnect {
            self.retire_server_session();
        }

        res
    }

    /// Disconnect from the server and wait until disconnected.
    /// This will set the `should_reconnect` flag to false on the session, indicating
    /// that it should not attempt to reconnect to the server. You may clear this flag
    /// yourself to
    pub async fn disconnect(&self) -> Result<(), SessionCloseError> {
        self.request_disconnect(true).await
    }

    /// Disconnect without deleting retained subscriptions, using one original close deadline.
    pub async fn disconnect_without_delete_subscriptions(&self) -> Result<(), SessionCloseError> {
        self.request_disconnect(false).await
    }

    /// Own the once-only close intent and wait for the actual loop's retained completion.
    async fn request_disconnect(
        &self,
        delete_subscriptions: bool,
    ) -> Result<(), SessionCloseError> {
        self.should_reconnect.store(false, Ordering::Release);
        self.lifecycle
            .request_close(self.request_timeout, delete_subscriptions)
            .map_err(SessionCloseError::rejected)?;
        if !self.lifecycle.loop_running() {
            // No managed loop entered transport I/O. Manual low-level transports have their own owner.
            let result = if self.channel.has_session() {
                Err(StatusCode::BadInvalidState.into())
            } else {
                Ok(())
            };
            self.retire_server_session();

            self.lifecycle.finish(result);
        }
        self.lifecycle.wait_closed().await;
        if self.lifecycle.failed() {
            Err(SessionCloseError::completed(self.lifecycle.clone()))
        } else {
            Ok(())
        }
    }

    /// Request the same bounded managed shutdown when the returned guard is dropped.
    pub fn close_on_drop(&self) -> SessionDropGuard {
        SessionDropGuard {
            lifecycle: self.lifecycle.clone(),
            timeout: self.request_timeout,
        }
    }

    /// Get the decoding options used by the session.
    pub fn decoding_options(&self) -> &DecodingOptions<'static> {
        &self.decoding_options
    }

    /// Get a reference to the inner secure channel.
    pub fn channel(&self) -> &AsyncSecureChannel {
        &self.channel
    }

    /// Get the next request handle.
    pub fn request_handle(&self) -> IntegerId {
        self.channel.request_handle()
    }

    /// Get a reference to the global encoding context.
    pub fn encoding_context(&self) -> &RwLock<ContextOwned> {
        self.channel.encoding_context()
    }

    /// Get the target endpoint for the session.
    pub fn endpoint_info(&self) -> &EndpointInfo {
        self.channel.endpoint_info()
    }

    /// Add a type loader to the encoding context.
    /// Note that there is no mechanism to ensure uniqueness,
    /// you should avoid adding the same type loader more than once, it will
    /// work, but there will be a small performance overhead.
    pub fn add_type_loader(&self, type_loader: Arc<dyn TypeLoader>) {
        self.encoding_context()
            .write()
            .loaders_mut()
            .add(type_loader);
    }

    /// Get a reference to the encoding
    pub fn context(&self) -> Arc<RwLock<ContextOwned>> {
        self.channel.secure_channel.read().context_arc()
    }

    /// Create a browser, used to recursively browse the node hierarchy.
    ///
    /// You must call `handler` on the returned browser and set a browse policy
    /// before it can be used. You can, for example, use [BrowseFilter](crate::browser::BrowseFilter)
    pub fn browser(&self) -> Browser<'_, (), DefaultRetryPolicy<'_>> {
        Browser::new(
            self,
            (),
            DefaultRetryPolicy::new(ExponentialBackoff::new(
                Duration::from_secs(30),
                Some(5),
                Duration::from_millis(500),
            )),
        )
    }

    /// Read and publish a validated namespace snapshot under one absolute deadline and identity.
    pub async fn read_namespace_array(&self, deadline: Instant) -> Result<NamespaceMap, Error> {
        let identity = self.server_session().ok_or_else(|| {
            Error::new(
                StatusCode::BadSessionIdInvalid,
                "namespace read requires a live session",
            )
        })?;
        let budget = self.encoding_context().read().allocation_budget().clone();
        let response = Read::new(self)
            .nodes_to_read(vec![ReadValueId::from(NodeId::from(
                VariableId::ServerNamespaceArray,
            ))])
            .timestamps_to_return(TimestampsToReturn::Neither)
            .max_age(0.0)
            .deadline(deadline)
            .send(self.channel())
            .await?;
        let results = response.results.as_ref().ok_or_else(|| {
            Error::new(
                StatusCode::BadDecodingError,
                "NamespaceArray response omitted its result",
            )
        })?;
        if results.len() != 1 {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "NamespaceArray response count is not one",
            ));
        }
        let value = &results[0];
        let status = value.status.unwrap_or(StatusCode::Good);
        if !status.is_good() {
            return Err(Error::new(status, "NamespaceArray is not good quality"));
        }
        let Some(Variant::Array(array)) = &value.value else {
            return Err(Error::new(
                StatusCode::BadTypeMismatch,
                "NamespaceArray is not a String array",
            ));
        };
        let namespaces = NamespaceMap::from_array(array.as_ref(), &budget)?;
        self.channel
            .install_namespaces(&identity, namespaces.clone(), deadline)?;
        Ok(namespaces)
    }

    /// Return index of supplied namespace url from cache
    pub fn get_namespace_index_from_cache(&self, url: &str) -> Option<u16> {
        self.encoding_context().read().namespaces().get_index(url)
    }

    /// Return index of supplied namespace url
    /// by first looking at namespace cache and querying server if necessary
    pub async fn get_namespace_index(&self, url: &str) -> Result<u16, Error> {
        if let Some(idx) = self.get_namespace_index_from_cache(url) {
            return Ok(idx);
        };
        let deadline = Instant::now()
            .checked_add(self.request_timeout)
            .ok_or_else(|| {
                Error::new(StatusCode::BadTimeout, "namespace lookup deadline overflow")
            })?;
        let map = self.read_namespace_array(deadline).await?;
        let idx = map.get_index(url).ok_or_else(|| {
            Error::new(
                StatusCode::BadNoMatch,
                format!(
                    "Url {} not found in namespace array. Namspace array is {:?}",
                    url, map
                ),
            )
        })?;
        Ok(idx)
    }
}
