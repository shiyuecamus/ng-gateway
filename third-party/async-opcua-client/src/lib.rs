// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! The OPC UA Client module contains the functionality necessary for a client to connect to an OPC UA server,
//! authenticate itself, send messages, receive responses, get values, browse the address space and
//! provide callbacks for things to be propagated to the client.
//!
//! A client has to specify the endpoint description they wish to connect to, security policy and other
//! configurable options, e.g. paths to PKI keys. All of this is encapsulated in a [`Client`] object.
//!
//! One of these may be made programatically using a [`ClientBuilder`] or from a preexisting [`ClientConfig`]
//! which can be loaded fully or partially from disk. Use the way that suits you.
//!
//! Once the `Client` is created it can connect to a server by creating a [`Session`]. Multiple sessions
//! can be created from the same client. Functions on the [`Session`] correspond to OPC UA services so
//! it can be used to:
//!
//! * Discover endpoints
//! * Activate a session
//! * Create / modify / delete subscriptions
//! * Create / modify / delete monitored items
//! * Read and write values
//! * Browse the address space
//! * Add or remove nodes
//!
//! Functionality is synchronous and housekeeping such as renewing the active session and sending publish requests is
//! handled automatically.
//!
//! Data change and event notifications are via asynchronous callbacks.
//!
//! # Example
//!
//! Here is a complete example of a client that connects to the `samples/simple-server`, subscribes
//! to some values and prints out changes to those values. This example corresponds to the one
//! described in the in docs/client.md tutorial.
//!
//! ```no_run
//! use std::sync::Arc;
//! use std::time::Duration;
//! // Import the canonical client and types crates directly.
//! use opcua_client::{ClientBuilder, IdentityToken, Session, DataChangeCallback, MonitoredItem};
//! use opcua_client::services::{CreateSubscription, CreateMonitoredItems};
//! use opcua_types::{
//!     EndpointDescription, MessageSecurityMode, UserTokenPolicy, Error,
//!     NodeId, TimestampsToReturn, MonitoredItemCreateRequest, DataValue
//! };
//!
//! #[tokio::main]
//! async fn main() {
//!     let budget = ng_gateway_runtime::admission::ByteBudget::try_new(ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout").checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES).expect("test quota total")).expect("test budget admission");
//!     let mut client = ClientBuilder::new("pki", budget)
//!         .application_name("My First Client")
//!         .application_uri("urn:MyFirstClient")
//!         .create_sample_keypair(true)
//!         .trust_server_certs(false)
//!         .session_retry_limit(3)
//!         .client().unwrap();
//!
//!     // Create an endpoint. The EndpointDescription can be made from a tuple consisting of
//!     // the endpoint url, security policy, message security mode and user token policy.
//!     let endpoint: EndpointDescription = ("opc.tcp://localhost:4855/", "None", MessageSecurityMode::None, UserTokenPolicy::anonymous()).into();
//!
//!     // Create the session and event loop
//!     let (session, event_loop) = client.connect_to_matching_endpoint(endpoint, IdentityToken::Anonymous).await.unwrap();
//!     let handle = tokio::spawn(event_loop.run());
//!
//!     session.wait_for_connection().await;
//!
//!     // Create a subscription and monitored items
//!     if subscribe_to_values(&session).await.is_ok() {
//!         handle.await.unwrap();
//!     } else {
//!         println!("Error creating subscription");
//!     }
//! }
//!
//! async fn subscribe_to_values(session: &Session) -> Result<(), Error> {
//!     // Create a subscription polling every 2s with a callback
//!     let subscription_id = session.create_subscription(
//!         CreateSubscription::new(session)
//!             .publishing_interval(Duration::from_secs(2))
//!             .max_lifetime_count(30)
//!             .max_keep_alive_count(10),
//!         {let callback_budget=session.encoding_context().read().allocation_budget().clone();opcua_client::callback::SubscriptionCallback::build(opcua_types::admission::DecodeScope::new(&callback_budget),|scope|DataChangeCallback::new(scope,
//!             |value, monitored_item| {
//!                 println!("Data change from server:");
//!                 print_value(value, monitored_item);
//!             }
//!         ))?}
//!     ).await?;
//!     // Create some monitored items
//!     let budget=session.encoding_context().read().allocation_budget().clone();
//!     let scope=opcua_types::admission::DecodeScope::new(&budget);
//!     let items=scope.vector::<MonitoredItemCreateRequest>(4)?;
//!     let mut items_to_create=scope.finish(items);
//!     for name in ["v1","v2","v3","v4"] {
//!         let node=opcua_types::admission::Decoded::<NodeId>::try_from((
//!             2,format_args!("{name}"),opcua_types::admission::DecodeScope::new(&budget)))?;
//!         items_to_create.append(node,|items,node|items.push(node.into()))?;
//!     }
//!     let _ = session.create_monitored_items(
//!         CreateMonitoredItems::new(subscription_id, session)
//!             .timestamps_to_return(TimestampsToReturn::Both)
//!             .items_to_create(items_to_create)
//!     ).await?;
//!     Ok(())
//! }
//!
//! fn print_value(data_value: &DataValue, item: &MonitoredItem) {
//!    let node_id = &item.item_to_monitor().node_id;
//!    if let Some(ref value) = data_value.value {
//!        println!("Item \"{}\", Value = {:?}", node_id, value);
//!    } else {
//!        println!("Item \"{}\", Value not supplied, status: {}", node_id, data_value.status());
//!    }
//! }
//! ```
//!
//! [`Client`]: ./client/struct.Client.html
//! [`ClientConfig`]: ./config/struct.ClientConfig.html
//! [`ClientBuilder`]: ./client_builder/struct.ClientBuilder.html
//! [`Session`]: ./session/struct.Session.html

pub mod browser;
/// Original-domain shared subscription callback ownership.
pub mod callback;
pub mod lifecycle;
pub mod publication;

mod builder;
mod config;
pub mod custom_types;
mod identity_token;
mod retry;
mod session;
pub mod session_identity;
pub mod transport;

/// Serialize healthy peer scenarios sharing the process-wide certificate verifier.
#[cfg(test)]
pub(crate) static CERTIFICATE_PEER_TEST_CPU: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

pub use builder::ClientBuilder;
pub use config::{ClientConfig, ClientEndpoint, ClientUserToken, ANONYMOUS_USER_TOKEN_ID};
pub use retry::{ExponentialBackoff, SessionRetryPolicy};
pub use session::{
    Client, ConnectionSource, DataChangeCallback, DefaultRetryPolicy, DirectConnectionSource,
    EventCallback, HistoryReadAction, HistoryUpdateAction, MonitoredItem, MonitoredItemMap,
    OnSubscriptionNotification, OnSubscriptionNotificationCore, RequestRetryPolicy, Session,
    SessionActivity, SessionBuilder, SessionConnectMode, SessionEventLoop, SessionPollResult,
    Subscription, SubscriptionActivity, SubscriptionCallbacks, UARequest,
};
pub use transport::AsyncSecureChannel;

/// This module contains utilities for reverse connect. Allowing you to
/// connect to a server by having the server initiate the connection to the client.
pub mod reverse_connect {
    pub use super::{
        session::ReverseConnectionSource,
        transport::tcp::{ReverseHelloVerifier, ReverseTcpConnector, TcpConnectorReceiver},
    };
}

pub mod services {
    //! This module contains request builders for most OPC-UA services.
    //! Typically you can just use the methods on [`super::Session`], but if you need to specify
    //! diagnostics, set a custom timeout, or do other header manipulation, you must use the
    //! raw request builders.
    //! Note that these let you pass a session manually, in this case you are responsible for
    //! passing a valid session matching the secure channel.

    pub mod method;
    pub mod write;
    pub use super::session::{
        ActivateSession, AddNodes, AddReferences, Browse, BrowseNext, Cancel, CloseSession,
        CreateMonitoredItems, CreateSession, CreateSubscription, DeleteMonitoredItems, DeleteNodes,
        DeleteReferences, DeleteSubscriptions, HistoryRead, HistoryUpdate, ModifyMonitoredItems,
        ModifySubscription, Publish, Read, RegisterNodes, Republish, SetMonitoringMode,
        SetPublishingMode, SetTriggering, TransferSubscriptions, TranslateBrowsePaths,
        UnregisterNodes,
    };

    /// Utilities for working with subscriptions.
    pub mod subscriptions {
        pub use crate::session::{
            PreInsertMonitoredItems, PublishLimits, SubscriptionCache, SubscriptionEventLoopState,
        };
    }
}

pub use identity_token::{IdentityToken, IssuedTokenSource, IssuedTokenWrapper, Password};
