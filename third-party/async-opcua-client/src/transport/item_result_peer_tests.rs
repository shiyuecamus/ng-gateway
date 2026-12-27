//! Mixed operation results through actual managed services, native decoding and cached owners.

use crate::{
    services::{
        method::{CallFailure, PreparedCall},
        CreateMonitoredItems, CreateSubscription,
    },
    Client, ClientBuilder, Session, SubscriptionCallbacks,
};
use futures::FutureExt;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::{
    comms::{chunker::Chunker, sequence_number::SequenceNumberHandle},
    messages::OutboundMessage,
    ResponseMessage,
};
use opcua_types::admission::shared::SharedDecoded;
use opcua_types::{admission::DecodeScope, ByteString, NodeId, StatusCode};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// An owned real client/session and controlled native peer, with isolated explicit authorities.
struct Fixture {
    session: SharedDecoded<Session>,
    receive: crate::transport::admission::RequestRecv,
    client: Client,
    _directory: tempfile::TempDir,
    budget: ByteBudget,
    observations: Arc<std::sync::Mutex<Vec<(u32, u32)>>>,
}

impl Fixture {
    /// Establish valid original credentials without introducing a shared gateway or field peer.
    fn new() -> anyhow::Result<Self> {
        let root107 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(
            root107
                .checked_add(16 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission");
        let directory = tempfile::tempdir()?;
        let client = ClientBuilder::new(directory.path(), budget.clone())
            .application_name("Actual item result publication")
            .application_uri("urn:ng:actual-item-result")
            .product_uri("urn:ng:actual-item-result")
            .client()
            .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
        let endpoint = DecodeScope::new(&budget).finish(opcua_types::EndpointDescription::from(
            "opc.tcp://127.0.0.1:4840/",
        ));
        let (session, event_loop) = client
            .session_builder()
            .connect_to_endpoint_directly(endpoint)?
            .build(Arc::clone(client.certificate_store()))?;
        drop(event_loop);
        let channel = session.channel();
        channel.secure_channel.write().install_security_token(
            opcua_types::ChannelSecurityToken {
                channel_id: 1,
                token_id: 1,
                created_at: opcua_types::DateTime::now(),
                revised_lifetime: 60000,
            },
            &ByteString::null(),
        )?;
        let token = opcua_types::session::SessionAuthenticationToken::new(
            &NodeId::new(2, 123u32),
            &budget,
        )?;
        channel.update_from_created_session(
            channel.begin_session_creation()?,
            &NodeId::new(2, 456u32),
            &ByteString::from([0x66; 32].as_slice()),
            &ByteString::null(),
            &token,
        )?;
        let (send, receive) = crate::transport::admission::RequestSend::new(
            crate::transport::admission::RequestSend::DEFAULT_SERVICE_LIMIT,
            crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
            Arc::clone(&channel.encoding_context),
        )?;
        drop(channel.request_send.write().replace(send));
        Ok(Self {
            session,
            receive,
            client,
            _directory: directory,
            budget,
            observations: Arc::new(std::sync::Mutex::new(Vec::new())),
        })
    }

    /// Encode/decode the actual wire response before publishing through its original reply owner.
    fn respond(
        &self,
        outgoing: crate::transport::OutgoingMessage,
        response: ResponseMessage,
    ) -> anyhow::Result<()> {
        assert_eq!(
            response.response_header().request_handle,
            outgoing.request.request_handle()
        );
        let chunks = {
            let secure = self.session.channel().secure_channel.read();
            Chunker::encode(
                SequenceNumberHandle::new(true),
                1,
                0,
                0,
                0,
                &secure,
                &response,
            )?
        };
        let decoded = {
            let secure = self.session.channel().secure_channel.read();
            Chunker::decode::<ResponseMessage>(chunks.iter(), &secure, None)?
        };
        outgoing
            .callback
            .ok_or_else(|| anyhow::anyhow!("native reply owner missing"))?
            .complete(Ok(decoded));
        Ok(())
    }

    /// Create the subscription and both items through the actual native service consumers.
    async fn create_items(&mut self) -> anyhow::Result<()> {
        let session = self.session.clone();
        let observations = Arc::clone(&self.observations);
        let mut create = Box::pin(session.create_subscription(
            CreateSubscription::new(&session),
            {
                let callback_budget = session
                    .encoding_context()
                    .read()
                    .allocation_budget()
                    .clone();
                crate::callback::SubscriptionCallback::build(
                    DecodeScope::new(&callback_budget),
                    |scope| {
                        SubscriptionCallbacks::new(
                            scope,
                            |_| {},
                            move |_, item| {
                                observations
                                    .lock()
                                    .expect("test observations")
                                    .push((item.id(), item.client_handle()));
                            },
                            |_, _| {},
                        )
                    },
                )?
            },
        ));
        assert!(create.as_mut().now_or_never().is_none());
        let outgoing = self
            .receive
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("CreateSubscription missing"))?;
        let response = opcua_types::CreateSubscriptionResponse {
            response_header: opcua_types::ResponseHeader {
                request_handle: outgoing.request.request_handle(),
                ..Default::default()
            },
            subscription_id: 7,
            revised_publishing_interval: 1.0,
            revised_lifetime_count: 300,
            revised_max_keep_alive_count: 3,
        };
        self.respond(outgoing, response.into())?;
        assert_eq!(create.await?, 7);
        let scope = DecodeScope::new(&self.budget);
        let mut requests = scope.vector::<opcua_types::MonitoredItemCreateRequest>(2)?;
        for id in [101u32, 102] {
            requests.push(opcua_types::MonitoredItemCreateRequest {
                item_to_monitor: opcua_types::ReadValueId::new_value(NodeId::new(2, id)),
                monitoring_mode: opcua_types::MonitoringMode::Reporting,
                requested_parameters: opcua_types::MonitoringParameters {
                    sampling_interval: 100.0,
                    queue_size: 1,
                    discard_oldest: true,
                    ..Default::default()
                },
            });
        }
        let requests = scope.finish(requests);
        let mut create = Box::pin(session.create_monitored_items(
            CreateMonitoredItems::new(7, &session).items_to_create(requests),
        ));
        assert!(create.as_mut().now_or_never().is_none());
        let outgoing = self
            .receive
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("CreateMonitoredItems missing"))?;
        let response = opcua_types::CreateMonitoredItemsResponse {
            response_header: opcua_types::ResponseHeader {
                request_handle: outgoing.request.request_handle(),
                ..Default::default()
            },
            results: Some(
                [11, 12]
                    .into_iter()
                    .map(|id| opcua_types::MonitoredItemCreateResult {
                        status_code: StatusCode::Good,
                        monitored_item_id: id,
                        revised_sampling_interval: 100.0,
                        revised_queue_size: 1,
                        ..Default::default()
                    })
                    .collect(),
            ),
            diagnostic_infos: None,
        };
        self.respond(outgoing, response.into())?;
        assert_eq!(create.await?.len(), 2);
        Ok(())
    }

    /// Real native cache lookup keeps the owning subscription lock through every assertion.
    fn assert_item(&self, id: u32, interval: f64, queue: usize) {
        let state = self.session.subscription_state().lock();
        let subscription = state.get(7).expect("fixture subscription must exist");
        let item = subscription
            .monitored_items()
            .find(|item| item.id() == id)
            .expect("fixture item must survive");
        assert_eq!(
            item.sampling_interval(),
            interval,
            "item{id} sampling changed despite rejected operation"
        );
        assert_eq!(
            item.queue_size(),
            queue,
            "item{id} queue changed despite rejected operation"
        );
    }

    /// Use the real immutable notification job after releasing the original mutable cache.
    fn notify(
        &self,
        id: u32,
        message: &opcua_types::NotificationMessage,
        available: &[u32],
    ) -> opcua_types::EncodingResult<()> {
        let dispatch = {
            self.session
                .subscription_state()
                .lock()
                .prepare_notification(id, message, available)?
        };
        if let Some(dispatch) = dispatch {
            dispatch.dispatch(message);
        }
        Ok(())
    }

    /// Stop every controlled native owner before inspecting final original-domain credit.
    fn finish(self) {
        let Self {
            session,
            receive,
            client,
            _directory,
            budget,
            observations,
        } = self;
        drop(observations);
        drop(receive);
        drop(session);
        drop(client);
        drop(_directory);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
}

#[tokio::test]
async fn actual_mixed_modify_item_reply_preserves_every_failed_cached_item() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let original_handle = {
        let state = session.subscription_state().lock();
        let handle = state
            .get(7)
            .expect("fixture subscription")
            .monitored_items()
            .find(|item| item.id() == 11)
            .expect("original item")
            .client_handle();
        handle
    };
    let requested_filter = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |_| Ok(opcua_types::EventFilter::default()),
    )?;
    let returned_filter_result = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |scope| {
            let mut statuses = scope.vector::<StatusCode>(1)?;
            statuses.push(StatusCode::Good);
            Ok(opcua_types::EventFilterResult {
                select_clause_results: Some(statuses),
                ..Default::default()
            })
        },
    )?;
    let requests = [11, 12].map(|id| opcua_types::MonitoredItemModifyRequest {
        monitored_item_id: id,
        requested_parameters: opcua_types::MonitoringParameters {
            client_handle: if id == 11 { 7777 } else { 8888 },
            sampling_interval: 250.5,
            queue_size: 4,
            discard_oldest: false,
            filter: requested_filter.clone(),
        },
    });
    let mut operation = Box::pin(session.modify_monitored_items(
        7,
        opcua_types::TimestampsToReturn::Both,
        &requests,
    ));
    assert!(operation.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("ModifyMonitoredItems missing"))?;
    let response = opcua_types::ModifyMonitoredItemsResponse {
        response_header: opcua_types::ResponseHeader {
            request_handle: outgoing.request.request_handle(),
            ..Default::default()
        },
        results: Some(vec![
            opcua_types::MonitoredItemModifyResult {
                status_code: StatusCode::Good,
                revised_sampling_interval: 250.5,
                revised_queue_size: 4,
                filter_result: returned_filter_result,
            },
            opcua_types::MonitoredItemModifyResult {
                status_code: StatusCode::BadUserAccessDenied,
                ..Default::default()
            },
        ]),
        diagnostic_infos: None,
    };
    fixture.respond(outgoing, response.into())?;
    let results = operation.await?;
    assert_eq!(results[1].status_code, StatusCode::BadUserAccessDenied);
    fixture.assert_item(12, 100.0, 1);
    fixture.assert_item(11, 250.5, 4);
    {
        let state = session.subscription_state().lock();
        let item = state
            .get(7)
            .expect("fixture subscription")
            .monitored_items()
            .find(|item| item.id() == 11)
            .expect("accepted item");
        assert!(
            !item.discard_oldest(),
            "successful modify lost the requested discard policy"
        );
        assert_eq!(
            item.client_handle(),
            7777,
            "successful modify retained an obsolete notification handle"
        );
    }
    {
        let state = session.subscription_state().lock();
        let subscription = state.get(7).expect("fixture subscription");
        let accepted = subscription
            .monitored_items()
            .find(|item| item.id() == 11)
            .expect("accepted item");
        let denied = subscription
            .monitored_items()
            .find(|item| item.id() == 12)
            .expect("denied item");
        assert!(accepted
            .requested_filter()
            .inner_is::<opcua_types::EventFilter>());
        assert!(accepted
            .filter_result()
            .inner_is::<opcua_types::EventFilterResult>());
        assert_eq!(
            accepted
                .filter_result()
                .inner_as::<opcua_types::EventFilterResult>()
                .expect("actual decoded diagnostics")
                .select_clause_results
                .as_deref(),
            Some([StatusCode::Good].as_slice())
        );
        assert!(denied.requested_filter().type_id().is_none());
        assert!(denied.filter_result().type_id().is_none());
    }
    // Drive the actual notification dispatcher, including both the new and obsolete handles.
    let notification = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |scope| {
            let mut values = scope.vector::<opcua_types::MonitoredItemNotification>(2)?;
            for handle in [7777, original_handle] {
                values.push(opcua_types::MonitoredItemNotification {
                    client_handle: handle,
                    value: opcua_types::DataValue::default(),
                });
            }
            Ok(opcua_types::DataChangeNotification {
                monitored_items: Some(values),
                diagnostic_infos: None,
            })
        },
    )?;
    let notification = opcua_types::NotificationMessage {
        notification_data: Some(vec![notification]),
        sequence_number: 3,
        ..Default::default()
    };
    fixture.notify(7, &notification, &[])?;
    assert_eq!(
        fixture
            .observations
            .lock()
            .expect("test observations")
            .as_slice(),
        &[(11, 7777)]
    );
    drop(notification);
    drop(requests);
    drop(requested_filter);
    drop(results);
    drop(session);
    fixture.finish();
    Ok(())
}

#[tokio::test]
async fn actual_denied_delete_item_reply_preserves_rejected_cached_owners() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut operation = Box::pin(session.delete_monitored_items(7, &[11, 12]));
    assert!(operation.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("DeleteMonitoredItems missing"))?;
    let response = opcua_types::DeleteMonitoredItemsResponse {
        response_header: opcua_types::ResponseHeader {
            request_handle: outgoing.request.request_handle(),
            ..Default::default()
        },
        results: Some(vec![StatusCode::Good, StatusCode::BadUserAccessDenied]),
        diagnostic_infos: None,
    };
    fixture.respond(outgoing, response.into())?;
    let results = operation.await?;
    assert_eq!(
        results.as_slice(),
        &[StatusCode::Good, StatusCode::BadUserAccessDenied]
    );
    fixture.assert_item(12, 100.0, 1);
    assert!(!fixture
        .session
        .subscription_state()
        .lock()
        .get(7)
        .expect("fixture subscription")
        .monitored_items()
        .any(|item| item.id() == 11));
    drop(results);
    drop(session);
    fixture.finish();
    Ok(())
}

#[tokio::test]
async fn actual_denied_delete_subscription_reply_preserves_subscription_and_callbacks(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut operation = Box::pin(session.delete_subscriptions(&[7]));
    assert!(operation.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("DeleteSubscriptions missing"))?;
    let response = opcua_types::DeleteSubscriptionsResponse {
        response_header: opcua_types::ResponseHeader {
            request_handle: outgoing.request.request_handle(),
            ..Default::default()
        },
        results: Some(vec![StatusCode::BadUserAccessDenied]),
        diagnostic_infos: None,
    };
    fixture.respond(outgoing, response.into())?;
    let results = operation.await?;
    assert_eq!(results.as_slice(), &[StatusCode::BadUserAccessDenied]);
    fixture.assert_item(11, 100.0, 1);
    fixture.assert_item(12, 100.0, 1);
    drop(results);
    drop(session);
    fixture.finish();
    Ok(())
}

/// Native deletion result shape is validated before retiring even the first cached owner.
#[tokio::test]
async fn malformed_native_item_delete_reply_preserves_the_complete_cache() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut operation = Box::pin(session.delete_monitored_items(7, &[11, 12]));
    assert!(operation.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("DeleteMonitoredItems missing"))?;
    let response = opcua_types::DeleteMonitoredItemsResponse {
        response_header: opcua_types::ResponseHeader {
            request_handle: outgoing.request.request_handle(),
            ..Default::default()
        },
        results: Some(vec![StatusCode::Good]),
        diagnostic_infos: None,
    };
    fixture.respond(outgoing, response.into())?;
    assert!(matches!(operation.await,Err(error)if error.status()==StatusCode::BadUnexpectedError));
    fixture.assert_item(11, 100.0, 1);
    fixture.assert_item(12, 100.0, 1);
    drop(session);
    fixture.finish();
    Ok(())
}

/// A short subscription-delete result cannot turn partial peer output into a cache-wide deletion.
#[tokio::test]
async fn malformed_native_subscription_delete_reply_preserves_subscription_and_items(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut operation = Box::pin(session.delete_subscriptions(&[7, 8]));
    assert!(operation.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("DeleteSubscriptions missing"))?;
    let response = opcua_types::DeleteSubscriptionsResponse {
        response_header: opcua_types::ResponseHeader {
            request_handle: outgoing.request.request_handle(),
            ..Default::default()
        },
        results: Some(vec![StatusCode::Good]),
        diagnostic_infos: None,
    };
    fixture.respond(outgoing, response.into())?;
    assert!(matches!(operation.await,Err(error)if error.status()==StatusCode::BadUnexpectedError));
    fixture.assert_item(11, 100.0, 1);
    fixture.assert_item(12, 100.0, 1);
    drop(session);
    fixture.finish();
    Ok(())
}

/// Test-owned capture slots are explicitly cleared before fixture teardown, including failure unwind.
struct CapturedSession {
    slot: Arc<std::sync::Mutex<Option<SharedDecoded<Session>>>>,
}
impl CapturedSession {
    fn new(session: SharedDecoded<Session>) -> Self {
        Self {
            slot: Arc::new(std::sync::Mutex::new(Some(session))),
        }
    }
}
impl Drop for CapturedSession {
    fn drop(&mut self) {
        let retired = match self.slot.lock() {
            Ok(mut slot) => slot.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        drop(retired);
    }
}

/// User capture destruction may inspect native state; the cache mutex must already be released.
struct ReentrantDrop {
    session: Arc<std::sync::Mutex<Option<SharedDecoded<Session>>>>,
    observed: Arc<std::sync::atomic::AtomicBool>,
}
impl crate::OnSubscriptionNotification for ReentrantDrop {}
impl Drop for ReentrantDrop {
    fn drop(&mut self) {
        let session = self
            .session
            .lock()
            .expect("fixture captured session")
            .as_ref()
            .cloned();
        if let Some(session) = session {
            let unlocked = session.subscription_state().try_lock().is_some();
            self.observed
                .store(unlocked, std::sync::atomic::Ordering::Release);
        }
    }
}

#[tokio::test]
async fn actual_accepted_subscription_delete_retires_callback_capture_outside_cache_lock(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let session = fixture.session.clone();
    let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let captured_session = CapturedSession::new(session.clone());
    let callback = ReentrantDrop {
        session: Arc::clone(&captured_session.slot),
        observed: Arc::clone(&observed),
    };
    let mut create = Box::pin(
        session.create_subscription(CreateSubscription::new(&session), {
            let callback_budget = session
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            crate::callback::SubscriptionCallback::build(
                DecodeScope::new(&callback_budget),
                |_| Ok(callback),
            )?
        }),
    );
    assert!(create.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("CreateSubscription missing"))?;
    let response = opcua_types::CreateSubscriptionResponse {
        response_header: opcua_types::ResponseHeader {
            request_handle: outgoing.request.request_handle(),
            ..Default::default()
        },
        subscription_id: 8,
        revised_publishing_interval: 1.0,
        revised_lifetime_count: 300,
        revised_max_keep_alive_count: 3,
    };
    fixture.respond(outgoing, response.into())?;
    assert_eq!(create.await?, 8);
    let mut operation = Box::pin(session.delete_subscriptions(&[8]));
    assert!(operation.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("DeleteSubscriptions missing"))?;
    let response = opcua_types::DeleteSubscriptionsResponse {
        response_header: opcua_types::ResponseHeader {
            request_handle: outgoing.request.request_handle(),
            ..Default::default()
        },
        results: Some(vec![StatusCode::Good]),
        diagnostic_infos: None,
    };
    fixture.respond(outgoing, response.into())?;
    let result = operation.await?;
    assert_eq!(result.as_slice(), &[StatusCode::Good]);
    assert!(
        observed.load(std::sync::atomic::Ordering::Acquire),
        "accepted callback capture destructor ran under cache mutex"
    );
    assert!(!session.subscription_state().lock().subscription_exists(8));
    drop(result);
    drop(captured_session);
    drop(session);
    fixture.finish();
    Ok(())
}

/// An older successful native reply must never modify a new owner reusing the same server ID.
#[tokio::test]
async fn actual_reused_item_identity_rejects_the_older_modify_reply() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let requested = [opcua_types::MonitoredItemModifyRequest {
        monitored_item_id: 11,
        requested_parameters: opcua_types::MonitoringParameters {
            client_handle: 7777,
            sampling_interval: 250.5,
            queue_size: 4,
            discard_oldest: false,
            ..Default::default()
        },
    }];
    let mut modify = Box::pin(session.modify_monitored_items(
        7,
        opcua_types::TimestampsToReturn::Both,
        &requested,
    ));
    assert!(modify.as_mut().now_or_never().is_none());
    let older = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("original modify missing"))?;
    let mut delete = Box::pin(session.delete_monitored_items(7, &[11]));
    assert!(delete.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("delete missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::DeleteMonitoredItemsResponse {
            response_header: header,
            results: Some(vec![StatusCode::Good]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(delete.await?[0].is_good());
    let scope = DecodeScope::new(&fixture.budget);
    let mut items = scope.vector::<opcua_types::MonitoredItemCreateRequest>(1)?;
    items.push(opcua_types::MonitoredItemCreateRequest {
        item_to_monitor: opcua_types::ReadValueId::new_value(NodeId::new(2, 999u32)),
        monitoring_mode: opcua_types::MonitoringMode::Reporting,
        requested_parameters: opcua_types::MonitoringParameters {
            client_handle: 9001,
            sampling_interval: 50.0,
            queue_size: 2,
            discard_oldest: true,
            ..Default::default()
        },
    });
    let mut create = Box::pin(session.create_monitored_items(
        CreateMonitoredItems::new(7, &session).items_to_create(scope.finish(items)),
    ));
    assert!(create.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("replacement create missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::CreateMonitoredItemsResponse {
            response_header: header,
            results: Some(vec![opcua_types::MonitoredItemCreateResult {
                status_code: StatusCode::Good,
                monitored_item_id: 11,
                revised_sampling_interval: 50.0,
                revised_queue_size: 2,
                ..Default::default()
            }]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(create.await?[0].result.status_code.is_good());
    let header = opcua_types::ResponseHeader {
        request_handle: older.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        older,
        opcua_types::ModifyMonitoredItemsResponse {
            response_header: header,
            results: Some(vec![opcua_types::MonitoredItemModifyResult {
                status_code: StatusCode::Good,
                revised_sampling_interval: 250.5,
                revised_queue_size: 4,
                ..Default::default()
            }]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(matches!(modify.await,Err(error)if error.status()==StatusCode::BadInvalidState));
    fixture.assert_item(11, 50.0, 2);
    {
        let state = session.subscription_state().lock();
        let subscription = state.get(7).expect("replacement subscription");
        let item = subscription
            .monitored_items()
            .find(|item| item.id() == 11)
            .expect("replacement item");
        assert_eq!(item.client_handle(), 9001);
        assert_eq!(item.item_to_monitor().node_id, NodeId::new(2, 999u32));
        assert!(item.discard_oldest());
    }
    drop(session);
    fixture.finish();
    Ok(())
}

/// A full original pool refuses replacement before changing any cache field and later recovers.
#[tokio::test]
async fn actual_modify_metadata_quota_refusal_preserves_batch_then_recovers() -> anyhow::Result<()>
{
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let requested = [11, 12].map(|id| opcua_types::MonitoredItemModifyRequest {
        monitored_item_id: id,
        requested_parameters: opcua_types::MonitoringParameters {
            client_handle: if id == 11 { 7777 } else { 8888 },
            sampling_interval: 250.5,
            queue_size: 4,
            discard_oldest: false,
            ..Default::default()
        },
    });
    let mut modify = Box::pin(session.modify_monitored_items(
        7,
        opcua_types::TimestampsToReturn::Both,
        &requested,
    ));
    assert!(modify.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("modify missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::ModifyMonitoredItemsResponse {
            response_header: header,
            results: Some(
                [0, 1]
                    .map(|_| opcua_types::MonitoredItemModifyResult {
                        status_code: StatusCode::Good,
                        revised_sampling_interval: 250.5,
                        revised_queue_size: 4,
                        ..Default::default()
                    })
                    .into(),
            ),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    let mut pressure = ng_gateway_runtime::admission::ByteLease::new(fixture.budget.clone());
    assert!(pressure.grow(fixture.budget.limit() - fixture.budget.used_bytes()));
    assert!(
        matches!(modify.await,Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    fixture.assert_item(11, 100.0, 1);
    fixture.assert_item(12, 100.0, 1);
    {
        let state = session.subscription_state().lock();
        for item in state
            .get(7)
            .expect("original subscription")
            .monitored_items()
        {
            assert!(item.discard_oldest());
            assert_ne!(item.client_handle(), 7777);
            assert_ne!(item.client_handle(), 8888);
        }
    }
    drop(pressure);
    let mut retry = Box::pin(session.modify_monitored_items(
        7,
        opcua_types::TimestampsToReturn::Both,
        &requested,
    ));
    assert!(retry.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("retry missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::ModifyMonitoredItemsResponse {
            response_header: header,
            results: Some(
                [0, 1]
                    .map(|_| opcua_types::MonitoredItemModifyResult {
                        status_code: StatusCode::Good,
                        revised_sampling_interval: 250.5,
                        revised_queue_size: 4,
                        ..Default::default()
                    })
                    .into(),
            ),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(retry
        .await?
        .iter()
        .all(|result| result.status_code.is_good()));
    fixture.assert_item(11, 250.5, 4);
    fixture.assert_item(12, 250.5, 4);
    drop(session);
    fixture.finish();
    Ok(())
}

/// The public managed transfer service rejects short, long and absent corresponding result arrays.
#[tokio::test]
async fn actual_transfer_reply_requires_complete_input_correspondence() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    for results in [
        None,
        Some(Vec::new()),
        Some(vec![opcua_types::TransferResult::default(); 2]),
    ] {
        let mut transfer = Box::pin(session.transfer_subscriptions(&[7], true));
        assert!(transfer.as_mut().now_or_never().is_none());
        let outgoing = fixture
            .receive
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("TransferSubscriptions missing"))?;
        let header = opcua_types::ResponseHeader {
            request_handle: outgoing.request.request_handle(),
            ..Default::default()
        };
        fixture.respond(
            outgoing,
            opcua_types::TransferSubscriptionsResponse {
                response_header: header,
                results,
                diagnostic_infos: None,
            }
            .into(),
        )?;
        assert!(
            matches!(transfer.await,Err(error)if error.status()==StatusCode::BadUnexpectedError),
            "malformed transfer results reached managed cache/recreation callers"
        );
        fixture.assert_item(11, 100.0, 1);
        fixture.assert_item(12, 100.0, 1);
    }
    drop(session);
    fixture.finish();
    Ok(())
}

/// A real successful managed subscription must retain its resident storage in the original pool.
#[tokio::test]
async fn actual_subscription_resident_storage_retains_original_byte_credit() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let session = fixture.session.clone();
    let baseline = fixture.budget.used_bytes();
    let mut create = Box::pin(
        session.create_subscription(CreateSubscription::new(&session), {
            let callback_budget = session
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            crate::callback::SubscriptionCallback::build(
                DecodeScope::new(&callback_budget),
                |scope| SubscriptionCallbacks::new(scope, |_| {}, |_, _| {}, |_, _| {}),
            )?
        }),
    );
    assert!(create.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("CreateSubscription missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::CreateSubscriptionResponse {
            response_header: header,
            subscription_id: 7,
            revised_publishing_interval: 1.0,
            revised_lifetime_count: 300,
            revised_max_keep_alive_count: 3,
        }
        .into(),
    )?;
    assert_eq!(create.await?, 7);
    assert!(
        fixture.budget.used_bytes() > baseline,
        "live resident subscription tables/callback storage bypassed the original byte pool"
    );
    drop(session);
    fixture.finish();
    Ok(())
}

impl Fixture {
    /// Decode the actual queued request bytes under the originating client pool and check full consumption.
    fn decode_request<T: opcua_types::BinaryDecodable>(
        &self,
        outgoing: &crate::transport::OutgoingMessage,
    ) -> opcua_types::EncodingResult<opcua_types::admission::Decoded<T>> {
        let context = self.session.encoding_context().read();
        let scope = DecodeScope::new(&self.budget);
        let base = context.context();
        let scoped = base.with_decode_scope(&scope);
        let mut cursor = std::io::Cursor::new(outgoing.request.as_ref());
        let request = T::decode(&mut cursor, &scoped)?;
        assert_eq!(cursor.position() as usize, outgoing.request.as_ref().len());
        Ok(scope.finish(request))
    }
}

/// Recovery uses newly returned server IDs for the trigger and every linked item.
#[tokio::test]
async fn actual_recreation_remaps_triggering_to_new_server_item_identities() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut links = Box::pin(session.set_triggering(7, 11, &[12], &[]));
    assert!(links.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("initial SetTriggering missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::SetTriggeringResponse {
            response_header: header,
            add_results: Some(vec![StatusCode::Good]),
            ..Default::default()
        }
        .into(),
    )?;
    links.await?;
    let mut recreate = Box::pin(session.transfer_subscriptions_from_old_session());
    assert!(recreate.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("TransferSubscriptions missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::TransferSubscriptionsResponse {
            response_header: header,
            results: Some(vec![opcua_types::TransferResult {
                status_code: StatusCode::BadSubscriptionIdInvalid,
                ..Default::default()
            }]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(recreate.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("recreated subscription missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::CreateSubscriptionResponse {
            response_header: header,
            subscription_id: 70,
            revised_publishing_interval: 1.0,
            revised_lifetime_count: 300,
            revised_max_keep_alive_count: 3,
        }
        .into(),
    )?;
    assert!(recreate.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("recreated items missing"))?;
    let request = fixture.decode_request::<opcua_types::CreateMonitoredItemsRequest>(&outgoing)?;
    assert_eq!(request.subscription_id, 70);
    let requested = request
        .items_to_create
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("recreation lost items"))?;
    assert_eq!(requested.len(), 2);
    let results = requested
        .iter()
        .map(|item| opcua_types::MonitoredItemCreateResult {
            status_code: StatusCode::Good,
            monitored_item_id: match item.item_to_monitor.node_id.as_u32() {
                Some(101) => 1011,
                Some(102) => 1012,
                _ => panic!("unexpected node"),
            },
            revised_sampling_interval: 100.0,
            revised_queue_size: 1,
            ..Default::default()
        })
        .collect();
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::CreateMonitoredItemsResponse {
            response_header: header,
            results: Some(results),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    drop(request);
    assert!(recreate.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("recreated trigger missing"))?;
    let request = fixture.decode_request::<opcua_types::SetTriggeringRequest>(&outgoing)?;
    assert_eq!(request.subscription_id, 70);
    assert_eq!(
        request.triggering_item_id, 1011,
        "recreation reused the previous server's trigger ID"
    );
    assert_eq!(
        request.links_to_add.as_deref(),
        Some([1012u32].as_slice()),
        "recreation reused previous linked server IDs"
    );
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::SetTriggeringResponse {
            response_header: header,
            add_results: Some(vec![StatusCode::Good]),
            ..Default::default()
        }
        .into(),
    )?;
    drop(request);
    recreate.await?;
    {
        let state = session.subscription_state().lock();
        assert!(state.get(7).is_none());
        let subscription = state.get(70).expect("recreated subscription");
        let mut ids = subscription
            .monitored_items()
            .map(|item| item.id())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, [1011, 1012]);
    }
    drop(session);
    fixture.finish();
    Ok(())
}

/// A failed service header cannot authorize successful-looking per-link results or mutate the cache.
#[tokio::test]
async fn actual_trigger_service_failure_preserves_the_original_complete_set() -> anyhow::Result<()>
{
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut operation = Box::pin(session.set_triggering(7, 11, &[12], &[]));
    assert!(operation.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("SetTriggering missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        service_result: StatusCode::BadUserAccessDenied,
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::SetTriggeringResponse {
            response_header: header,
            add_results: Some(vec![StatusCode::Good]),
            ..Default::default()
        }
        .into(),
    )?;
    assert!(matches!(operation.await,Err(error)if error.status()==StatusCode::BadUserAccessDenied));
    {
        let state = session.subscription_state().lock();
        let subscription = state.get(7).expect("original subscription");
        let item = subscription
            .monitored_items()
            .find(|item| item.id() == 11)
            .expect("original triggering item");
        assert!(item.triggered_items().is_empty());
    }
    drop(session);
    fixture.finish();
    Ok(())
}

/// Repeated delivered retransmission keys retain one pending ACK without repeating application data.
#[tokio::test]
async fn actual_notification_dispatch_deduplicates_unconfirmed_retransmission_delivery(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let handle = {
        let state = session.subscription_state().lock();
        let subscription = state.get(7).expect("original subscription");
        let item = subscription
            .monitored_items()
            .find(|item| item.id() == 11)
            .expect("original item");
        item.client_handle()
    };
    let data = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |scope| {
            let mut values = scope.vector::<opcua_types::MonitoredItemNotification>(1)?;
            values.push(opcua_types::MonitoredItemNotification {
                client_handle: handle,
                value: opcua_types::DataValue::default(),
            });
            Ok(opcua_types::DataChangeNotification {
                monitored_items: Some(values),
                diagnostic_infos: None,
            })
        },
    )?;
    let message = opcua_types::NotificationMessage {
        sequence_number: 41,
        notification_data: Some(vec![data]),
        ..Default::default()
    };
    fixture.notify(7, &message, &[41])?;
    fixture.notify(7, &message, &[41])?;
    assert_eq!(
        fixture
            .observations
            .lock()
            .expect("observations")
            .as_slice(),
        &[(11, handle)]
    );
    assert_eq!(
        session
            .subscription_state()
            .lock()
            .acknowledgements
            .snapshot()?
            .request_values()?
            .len(),
        1
    );
    drop(message);
    drop(session);
    fixture.finish();
    Ok(())
}

/// A refused replacement keeps all desired items/callbacks and retires the incomplete new session.
#[tokio::test]
async fn actual_recovery_create_refusal_keeps_original_desired_model_and_retires_attempt(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut recovery = Box::pin(session.transfer_subscriptions_from_old_session());
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("transfer missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::TransferSubscriptionsResponse {
            response_header: header,
            results: Some(vec![opcua_types::TransferResult {
                status_code: StatusCode::BadSubscriptionIdInvalid,
                ..Default::default()
            }]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("replacement create missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        service_result: StatusCode::BadTooManySubscriptions,
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::CreateSubscriptionResponse {
            response_header: header,
            ..Default::default()
        }
        .into(),
    )?;
    assert!(
        matches!(recovery.await,Err(error)if error.status()==StatusCode::BadTooManySubscriptions)
    );
    fixture.assert_item(11, 100.0, 1);
    fixture.assert_item(12, 100.0, 1);
    assert!(session.channel().server_session().is_none());
    drop(session);
    fixture.finish();
    Ok(())
}

/// Cancellation after remote creation cannot publish an empty replacement or consume original callbacks.
#[tokio::test]
async fn actual_recovery_cancelled_after_remote_create_keeps_the_complete_original_cache(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut recovery = Box::pin(session.transfer_subscriptions_from_old_session());
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("transfer missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::TransferSubscriptionsResponse {
            response_header: header,
            results: Some(vec![opcua_types::TransferResult {
                status_code: StatusCode::BadSubscriptionIdInvalid,
                ..Default::default()
            }]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("replacement create missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::CreateSubscriptionResponse {
            response_header: header,
            subscription_id: 70,
            revised_publishing_interval: 1.0,
            revised_lifetime_count: 300,
            revised_max_keep_alive_count: 3,
        }
        .into(),
    )?;
    assert!(recovery.as_mut().now_or_never().is_none());
    let queued = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("staged item request missing"))?;
    assert!(session.subscription_state().lock().get(70).is_none());
    drop(recovery);
    fixture.assert_item(11, 100.0, 1);
    fixture.assert_item(12, 100.0, 1);
    assert!(session.subscription_state().lock().get(70).is_none());
    assert!(session.channel().server_session().is_none());
    drop(queued);
    drop(session);
    fixture.finish();
    Ok(())
}

/// One rejected operation in a native item-creation reply leaves the original entire model intact.
#[tokio::test]
async fn actual_recovery_partial_item_refusal_never_publishes_partial_replacement(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut recovery = Box::pin(session.transfer_subscriptions_from_old_session());
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("transfer missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::TransferSubscriptionsResponse {
            response_header: header,
            results: Some(vec![opcua_types::TransferResult {
                status_code: StatusCode::BadSubscriptionIdInvalid,
                ..Default::default()
            }]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("replacement create missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::CreateSubscriptionResponse {
            response_header: header,
            subscription_id: 70,
            revised_publishing_interval: 1.0,
            revised_lifetime_count: 300,
            revised_max_keep_alive_count: 3,
        }
        .into(),
    )?;
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("staged item request missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::CreateMonitoredItemsResponse {
            response_header: header,
            results: Some(vec![
                opcua_types::MonitoredItemCreateResult {
                    status_code: StatusCode::Good,
                    monitored_item_id: 1011,
                    revised_sampling_interval: 100.0,
                    revised_queue_size: 1,
                    ..Default::default()
                },
                opcua_types::MonitoredItemCreateResult {
                    status_code: StatusCode::BadUserAccessDenied,
                    ..Default::default()
                },
            ]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(matches!(recovery.await,Err(error)if error.status()==StatusCode::BadUserAccessDenied));
    fixture.assert_item(11, 100.0, 1);
    fixture.assert_item(12, 100.0, 1);
    assert!(session.subscription_state().lock().get(70).is_none());
    assert!(session.channel().server_session().is_none());
    drop(session);
    fixture.finish();
    Ok(())
}

/// A new session explicitly republishes unread transfer data and never repeats already delivered data.
#[tokio::test]
async fn actual_new_session_recovery_republishes_only_unread_transferred_sequences(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let handle = {
        let state = session.subscription_state().lock();
        let sub = state.get(7).expect("original subscription");
        let item = sub
            .monitored_items()
            .find(|item| item.id() == 11)
            .expect("original item");
        item.client_handle()
    };
    let data = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |scope| {
            let mut values = scope.vector::<opcua_types::MonitoredItemNotification>(1)?;
            values.push(opcua_types::MonitoredItemNotification {
                client_handle: handle,
                value: opcua_types::DataValue::default(),
            });
            Ok(opcua_types::DataChangeNotification {
                monitored_items: Some(values),
                diagnostic_infos: None,
            })
        },
    )?;
    let delivered = opcua_types::NotificationMessage {
        sequence_number: 42,
        notification_data: Some(vec![data]),
        ..Default::default()
    };
    fixture.notify(7, &delivered, &[42])?;
    assert_eq!(fixture.observations.lock().expect("observations").len(), 1);
    session.retire_server_session();
    assert!(session
        .subscription_state()
        .lock()
        .acknowledgements
        .snapshot()?
        .request_values()?
        .is_empty());
    let token = opcua_types::session::SessionAuthenticationToken::new(
        &NodeId::new(2, 223u32),
        &fixture.budget,
    )?;
    session.channel().update_from_created_session(
        session.channel().begin_session_creation()?,
        &NodeId::new(2, 556u32),
        &ByteString::from([0x77; 32].as_slice()),
        &ByteString::null(),
        &token,
    )?;
    drop(token);
    let mut recovery = Box::pin(session.transfer_subscriptions_from_old_session());
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("transfer missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::TransferSubscriptionsResponse {
            response_header: header,
            results: Some(vec![opcua_types::TransferResult {
                status_code: StatusCode::Good,
                available_sequence_numbers: Some(vec![41, 42]),
            }]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("unread Republish missing"))?;
    let request = fixture.decode_request::<opcua_types::RepublishRequest>(&outgoing)?;
    assert_eq!(request.subscription_id, 7);
    assert_eq!(request.retransmit_sequence_number, 41);
    assert!(request.request_header.timeout_hint > 0);
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    let data = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |scope| {
            let mut values = scope.vector::<opcua_types::MonitoredItemNotification>(1)?;
            values.push(opcua_types::MonitoredItemNotification {
                client_handle: handle,
                value: opcua_types::DataValue::default(),
            });
            Ok(opcua_types::DataChangeNotification {
                monitored_items: Some(values),
                diagnostic_infos: None,
            })
        },
    )?;
    fixture.respond(
        outgoing,
        opcua_types::RepublishResponse {
            response_header: header,
            notification_message: opcua_types::NotificationMessage {
                sequence_number: 41,
                notification_data: Some(vec![data]),
                ..Default::default()
            },
        }
        .into(),
    )?;
    drop(request);
    recovery.await?;
    assert_eq!(
        fixture
            .observations
            .lock()
            .expect("observations")
            .as_slice(),
        &[(11, handle), (11, handle)]
    );
    let wire = session
        .subscription_state()
        .lock()
        .acknowledgements
        .snapshot()?
        .request_values()?;
    let mut sequences = wire
        .iter()
        .map(|value| value.sequence_number)
        .collect::<Vec<_>>();
    sequences.sort_unstable();
    assert_eq!(sequences, [41, 42]);
    assert!(session.channel().server_session().is_some());
    fixture.assert_item(11, 100.0, 1);
    fixture.assert_item(12, 100.0, 1);
    drop(wire);
    drop(delivered);
    drop(session);
    fixture.finish();
    Ok(())
}

/// Malformed transfer is not converted into a silent create fallback or a connected partial cache.
#[tokio::test]
async fn actual_recovery_malformed_transfer_aborts_before_replacement_and_keeps_desired_state(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let mut recovery = Box::pin(session.transfer_subscriptions_from_old_session());
    assert!(recovery.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("transfer missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::TransferSubscriptionsResponse {
            response_header: header,
            results: Some(Vec::new()),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(matches!(recovery.await,Err(error)if error.status()==StatusCode::BadUnexpectedError));
    fixture.assert_item(11, 100.0, 1);
    fixture.assert_item(12, 100.0, 1);
    assert!(session.channel().server_session().is_none());
    assert!(
        fixture.receive.recv().now_or_never().is_none(),
        "malformed transfer queued a fallback create"
    );
    drop(session);
    fixture.finish();
    Ok(())
}

/// An actual Publish callback may query the original state without executing beneath its cache mutex.
#[tokio::test]
async fn actual_publish_dispatch_releases_original_cache_mutex_before_application_callback(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let session = fixture.session.clone();
    let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let callback_observed = Arc::clone(&observed);
    let captured_session = CapturedSession::new(session.clone());
    let callback_session = Arc::clone(&captured_session.slot);
    let callback =
        crate::callback::SubscriptionCallback::build(DecodeScope::new(&fixture.budget), |scope| {
            SubscriptionCallbacks::new(
                scope,
                move |_| {
                    let session = callback_session
                        .lock()
                        .expect("fixture captured session")
                        .as_ref()
                        .cloned();
                    let available = session
                        .is_some_and(|session| session.subscription_state().try_lock().is_some());
                    callback_observed.store(available, std::sync::atomic::Ordering::Release);
                },
                |_, _| {},
                |_, _| {},
            )
        })?;
    let mut create =
        Box::pin(session.create_subscription(CreateSubscription::new(&session), callback));
    assert!(create.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("callback subscription missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::CreateSubscriptionResponse {
            response_header: header,
            subscription_id: 8,
            revised_publishing_interval: 1.0,
            revised_lifetime_count: 300,
            revised_max_keep_alive_count: 3,
        }
        .into(),
    )?;
    assert_eq!(create.await?, 8);
    let mut publish = Box::pin(session.publish());
    assert!(publish.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("actual Publish missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    let notification = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |_| Ok(opcua_types::StatusChangeNotification::default()),
    )?;
    fixture.respond(
        outgoing,
        opcua_types::PublishResponse {
            response_header: header,
            subscription_id: 8,
            available_sequence_numbers: Some(vec![1]),
            more_notifications: false,
            notification_message: opcua_types::NotificationMessage {
                sequence_number: 1,
                notification_data: Some(vec![notification]),
                ..Default::default()
            },
            results: Some(Vec::new()),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(!publish.await?);
    assert!(
        observed.load(std::sync::atomic::Ordering::Acquire),
        "application callback ran beneath the original subscription cache mutex"
    );
    drop(captured_session);
    drop(session);
    fixture.finish();
    Ok(())
}

/// A queued immutable view survives a real parameter replacement; steady-state guards clone at full quota.
#[tokio::test]
async fn actual_notification_observation_keeps_original_version_and_clones_at_full_quota(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let original = {
        let state = session.subscription_state().lock();
        let sub = state.get(7).expect("subscription");
        let item = sub
            .monitored_items()
            .find(|item| item.id() == 11)
            .expect("item");
        item.client_handle()
    };
    let data = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |scope| {
            let mut values = scope.vector::<opcua_types::MonitoredItemNotification>(1)?;
            values.push(opcua_types::MonitoredItemNotification {
                client_handle: original,
                value: opcua_types::DataValue::default(),
            });
            Ok(opcua_types::DataChangeNotification {
                monitored_items: Some(values),
                diagnostic_infos: None,
            })
        },
    )?;
    let message = opcua_types::NotificationMessage {
        sequence_number: 1,
        notification_data: Some(vec![data]),
        ..Default::default()
    };
    let first = {
        session
            .subscription_state()
            .lock()
            .prepare_notification(7, &message, &[])?
    }
    .expect("first dispatch");
    let mut pressure = ng_gateway_runtime::admission::ByteLease::new(fixture.budget.clone());
    assert!(pressure.grow(fixture.budget.limit() - fixture.budget.used_bytes()));
    let second = {
        session
            .subscription_state()
            .lock()
            .prepare_notification(7, &message, &[])?
    }
    .expect("shared dispatch");
    assert_eq!(fixture.budget.used_bytes(), fixture.budget.limit());
    second.dispatch(&message);
    drop(pressure);
    let requested = [opcua_types::MonitoredItemModifyRequest {
        monitored_item_id: 11,
        requested_parameters: opcua_types::MonitoringParameters {
            client_handle: 7777,
            sampling_interval: 250.5,
            queue_size: 4,
            discard_oldest: false,
            ..Default::default()
        },
    }];
    let mut modify = Box::pin(session.modify_monitored_items(
        7,
        opcua_types::TimestampsToReturn::Both,
        &requested,
    ));
    assert!(modify.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("modify missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::ModifyMonitoredItemsResponse {
            response_header: header,
            results: Some(vec![opcua_types::MonitoredItemModifyResult {
                status_code: StatusCode::Good,
                revised_sampling_interval: 250.5,
                revised_queue_size: 4,
                ..Default::default()
            }]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(modify.await?[0].status_code.is_good());
    // It resolves the original complete immutable model even though the live index no longer has this handle.
    first.dispatch(&message);
    let data = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |scope| {
            let mut values = scope.vector::<opcua_types::MonitoredItemNotification>(1)?;
            values.push(opcua_types::MonitoredItemNotification {
                client_handle: 7777,
                value: opcua_types::DataValue::default(),
            });
            Ok(opcua_types::DataChangeNotification {
                monitored_items: Some(values),
                diagnostic_infos: None,
            })
        },
    )?;
    let current = opcua_types::NotificationMessage {
        sequence_number: 2,
        notification_data: Some(vec![data]),
        ..Default::default()
    };
    fixture.notify(7, &current, &[])?;
    assert_eq!(
        fixture
            .observations
            .lock()
            .expect("observations")
            .as_slice(),
        &[(11, original), (11, original), (11, 7777)]
    );
    drop(current);
    drop(message);
    drop(session);
    fixture.finish();
    Ok(())
}

/// Accepted handle permutations keep both native lookup indexes coherent without erasing a newly claimed key.
#[tokio::test]
async fn actual_modify_handle_permutation_preserves_both_new_notification_bindings(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.create_items().await?;
    let session = fixture.session.clone();
    let handles = {
        let state = session.subscription_state().lock();
        let subscription = state.get(7).expect("subscription");
        [11, 12].map(|id| {
            subscription
                .monitored_items()
                .find(|item| item.id() == id)
                .expect("item")
                .client_handle()
        })
    };
    let requested = [11, 12]
        .into_iter()
        .enumerate()
        .map(|(index, id)| opcua_types::MonitoredItemModifyRequest {
            monitored_item_id: id,
            requested_parameters: opcua_types::MonitoringParameters {
                client_handle: handles[1 - index],
                sampling_interval: 250.5,
                queue_size: 2,
                discard_oldest: false,
                ..Default::default()
            },
        })
        .collect::<Vec<_>>();
    let mut operation = Box::pin(session.modify_monitored_items(
        7,
        opcua_types::TimestampsToReturn::Both,
        &requested,
    ));
    assert!(operation.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("modify permutation missing"))?;
    let header = opcua_types::ResponseHeader {
        request_handle: outgoing.request.request_handle(),
        ..Default::default()
    };
    fixture.respond(
        outgoing,
        opcua_types::ModifyMonitoredItemsResponse {
            response_header: header,
            results: Some(
                [0, 1]
                    .map(|_| opcua_types::MonitoredItemModifyResult {
                        status_code: StatusCode::Good,
                        revised_sampling_interval: 250.5,
                        revised_queue_size: 2,
                        ..Default::default()
                    })
                    .into(),
            ),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    assert!(operation
        .await?
        .iter()
        .all(|result| result.status_code.is_good()));
    // Probe the secondary resident index through actual creation admission, not the callback view.
    for handle in handles {
        let scope = DecodeScope::new(&fixture.budget);
        let mut values = scope.vector::<opcua_types::MonitoredItemCreateRequest>(1)?;
        values.push(opcua_types::MonitoredItemCreateRequest {
            item_to_monitor: opcua_types::ReadValueId::new_value(NodeId::new(2, 999u32)),
            monitoring_mode: opcua_types::MonitoringMode::Reporting,
            requested_parameters: opcua_types::MonitoringParameters {
                client_handle: handle,
                sampling_interval: 100.0,
                queue_size: 1,
                discard_oldest: true,
                ..Default::default()
            },
        });
        let result = session
            .create_monitored_items(
                CreateMonitoredItems::new(7, &session).items_to_create(scope.finish(values)),
            )
            .now_or_never()
            .expect("a resident handle must be refused before native queueing");
        assert!(
            matches!(result,Err(error)if error.status()==StatusCode::BadInvalidArgument),
            "an accepted permutation lost a resident secondary binding"
        );
    }
    let notification = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&fixture.budget),
        |scope| {
            let mut values = scope.vector::<opcua_types::MonitoredItemNotification>(2)?;
            for handle in handles {
                values.push(opcua_types::MonitoredItemNotification {
                    client_handle: handle,
                    value: opcua_types::DataValue::default(),
                });
            }
            Ok(opcua_types::DataChangeNotification {
                monitored_items: Some(values),
                diagnostic_infos: None,
            })
        },
    )?;
    let message = opcua_types::NotificationMessage {
        sequence_number: 2,
        notification_data: Some(vec![notification]),
        ..Default::default()
    };
    fixture.notify(7, &message, &[])?;
    assert_eq!(
        fixture
            .observations
            .lock()
            .expect("observations")
            .as_slice(),
        &[(12, handles[0]), (11, handles[1])]
    );
    fixture.assert_item(11, 250.5, 2);
    fixture.assert_item(12, 250.5, 2);
    drop(message);
    drop(session);
    fixture.finish();
    Ok(())
}

/// The device has two equally named methods. Only the exact ObjectId/MethodId
/// pair supplied at preparation may appear, and only after consuming the grant.
#[tokio::test]
async fn prepared_call_requires_a_live_original_session_and_a_single_explicit_send(
) -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let session = fixture.session.clone();
    let identity = session
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("missing server session"))?;
    let method = opcua_types::CallMethodRequest {
        object_id: NodeId::new(2, 31u32),
        method_id: NodeId::new(2, 32u32),
        input_arguments: Some(vec![
            opcua_types::Variant::Int32(53),
            opcua_types::Variant::Boolean(true),
        ]),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let before = fixture.budget.used_bytes();
    let first = PreparedCall::prepare(&session, &identity, vec![method.clone()], deadline).await?;
    assert!(fixture.receive.try_recv().is_err());
    drop(first);
    assert_eq!(fixture.budget.used_bytes(), before);
    let prepared =
        PreparedCall::prepare(&session, &identity, vec![method.clone()], deadline).await?;
    let handle = prepared.request_handle();
    assert!(fixture.receive.try_recv().is_err());
    let mut result = Box::pin(prepared.send());
    assert!(result.as_mut().now_or_never().is_none());
    let outgoing = fixture
        .receive
        .try_recv()
        .map_err(|_| anyhow::anyhow!("missing approved Call"))?;
    assert_eq!(outgoing.request.request_handle(), handle);
    let request = fixture.decode_request::<opcua_types::CallRequest>(&outgoing)?;
    assert_eq!(
        request.methods_to_call.as_deref(),
        Some(std::slice::from_ref(&method))
    );
    drop(request);
    let expected = vec![
        opcua_types::Variant::UInt64(9_007_199_254_740_993),
        opcua_types::Variant::Int32(53),
    ];
    fixture.respond(
        outgoing,
        opcua_types::CallResponse {
            response_header: opcua_types::ResponseHeader {
                request_handle: handle,
                ..Default::default()
            },
            results: Some(vec![opcua_types::CallMethodResult {
                status_code: StatusCode::Good,
                output_arguments: Some(expected.clone()),
                ..Default::default()
            }]),
            diagnostic_infos: None,
        }
        .into(),
    )?;
    let response = result.await.map_err(opcua_types::Error::from)?;
    assert_eq!(response.response_header.request_handle, handle);
    assert_eq!(
        response
            .results
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|r| r.output_arguments.as_ref()),
        Some(&expected)
    );
    drop(response);
    assert!(fixture.receive.try_recv().is_err());
    let stale = PreparedCall::prepare(&session, &identity, vec![method], deadline).await?;
    session.retire_server_session();
    assert!(
        matches!(stale.send().await,Err(CallFailure::NotSubmitted(e)) if e.status()==StatusCode::BadSessionIdInvalid)
    );
    assert!(fixture.receive.try_recv().is_err());
    drop(identity);
    drop(session);
    fixture.finish();
    Ok(())
}

#[tokio::test]
async fn prepared_call_rejects_mismatched_service_and_result_evidence() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let session = fixture.session.clone();
    let identity = session
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("missing session"))?;
    for (status, count, expected) in [
        (
            StatusCode::BadUserAccessDenied,
            1,
            StatusCode::BadUserAccessDenied,
        ),
        (StatusCode::Good, 0, StatusCode::BadUnexpectedError),
        (StatusCode::Good, 2, StatusCode::BadUnexpectedError),
    ] {
        let method = opcua_types::CallMethodRequest {
            object_id: NodeId::new(2, 31u32),
            method_id: NodeId::new(2, 34u32),
            input_arguments: None,
        };
        let prepared = PreparedCall::prepare(
            &session,
            &identity,
            vec![method],
            Instant::now() + Duration::from_secs(5),
        )
        .await?;
        let request_handle = prepared.request_handle();
        let mut result = Box::pin(prepared.send());
        assert!(result.as_mut().now_or_never().is_none());
        let outgoing = fixture
            .receive
            .try_recv()
            .map_err(|_| anyhow::anyhow!("missing approved Call"))?;
        fixture.respond(
            outgoing,
            opcua_types::CallResponse {
                response_header: opcua_types::ResponseHeader {
                    request_handle,
                    service_result: status,
                    ..Default::default()
                },
                results: Some(vec![opcua_types::CallMethodResult::default(); count]),
                diagnostic_infos: None,
            }
            .into(),
        )?;
        let failure = result.await.expect_err("malformed or rejected Call");
        assert_eq!(
            matches!(&failure, CallFailure::Rejected(_)),
            status.is_bad()
        );
        assert_eq!(opcua_types::Error::from(failure).status(), expected);
        assert!(fixture.receive.try_recv().is_err());
    }
    drop(identity);
    drop(session);
    fixture.finish();
    Ok(())
}
