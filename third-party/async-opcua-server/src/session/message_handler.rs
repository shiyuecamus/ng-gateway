use opcua_core::messages::OutboundMessage;
use std::{sync::Arc, time::Instant};

use chrono::Utc;
use futures::FutureExt;
use ng_gateway_runtime::admission::future::AdmittedFuture;
use opcua_core::RequestMessage;
use parking_lot::RwLock;
use std::panic::AssertUnwindSafe;
use tracing::Instrument;
use tracing::{debug, warn};

use crate::{
    authenticator::UserToken,
    info::ServerInfo,
    node_manager::{get_namespaces_for_user, NodeManagers, RequestContext},
    session::services,
    subscriptions::{PendingPublish, SubscriptionCache},
};
use opcua_types::admission::{shared::SharedDecoded, Decoded};
use opcua_types::namespaces::NamespaceMap;
use opcua_types::{ContextOwned, EncodingResult};
use opcua_types::{
    PublishRequest, ResponseHeader, SetTriggeringRequest, SetTriggeringResponse, StatusCode,
};

use super::{instance::Session, response::Response};

/// Type that takes care of incoming requests that have passed
/// the initial validation stage, meaning that they have a session and a valid
/// secure channel.
pub(crate) struct MessageHandler {
    node_managers: NodeManagers,
    info: Arc<ServerInfo>,
    subscriptions: Arc<SubscriptionCache>,
}

/// Result of a message. All messages should be able to yield a response, but
/// depending on the message this may take different forms.
pub(crate) enum HandleMessageResult {
    /// Actual admitted node-manager work polled and retired by its connection controller.
    AsyncMessage(AdmittedFuture<'static, EncodingResult<Decoded<Response>>>),
    /// A publish request, which takes a slightly different form, instead
    /// using a callback pattern.
    PublishResponse(PendingPublishRequest),
    /// A message that was resolved synchronously and returns a response immediately.
    SyncMessage(EncodingResult<Decoded<Response>>),
}

pub(crate) struct PendingPublishRequest {
    request_id: u32,
    request_handle: u32,
    recv: tokio::sync::oneshot::Receiver<Decoded<Response>>,
    encoding: SharedDecoded<ContextOwned>,
}

impl PendingPublishRequest {
    /// Receive a publish request response.
    /// This may take a long time, since publish requests can be open for
    /// arbitrarily long waiting for new data to be produced.
    pub(super) async fn recv(self) -> EncodingResult<Decoded<Response>> {
        match self.recv.await {
            Ok(response) => Ok(response),
            Err(_) => Ok(Response::fault(
                self.request_handle,
                StatusCode::BadInternalError,
                self.request_id,
                &self.encoding,
            )),
        }
    }
}

/// Wrapper around information necessary for executing a request.
pub(super) struct Request<T> {
    pub request: Box<T>,
    /// Same original native receipt used by the controller to derive the deadline.
    pub received_at: Instant,
    pub deadline: Instant,
    pub encoding: SharedDecoded<ContextOwned>,
    pub request_id: u32,
    pub request_handle: u32,
    pub info: Arc<ServerInfo>,
    pub session: Arc<RwLock<Session>>,
    pub token: UserToken,
    pub subscriptions: Arc<SubscriptionCache>,
    pub session_id: u32,
}

/// Convenient macro for creating a response containing a service fault.
macro_rules! service_fault {
    ($req:ident, $status:expr) => {
        crate::session::response::Response::fault(
            $req.request_handle,
            $status,
            $req.request_id,
            &$req.encoding,
        )
    };
}

impl<T> Request<T> {
    /// Create a new request.
    fn new(
        request: Box<T>,
        data: RequestData,
        info: Arc<ServerInfo>,
        subscriptions: Arc<SubscriptionCache>,
    ) -> Self {
        Self {
            request,
            received_at: data.received_at,
            deadline: data.deadline,
            encoding: data.encoding,
            request_id: data.request_id,
            request_handle: data.request_handle,
            info,
            session: data.session,
            token: data.token,
            subscriptions,
            session_id: data.session_id,
        }
    }

    /// Get a request context object from this request.
    pub(super) fn context(&self) -> RequestContext {
        RequestContext {
            current_node_manager_index: 0,
            namespaces: self.encoding.namespaces().clone(),
            operation_received_at: Some(self.received_at),
            operation_deadline: Some(self.deadline),
            session: self.session.clone(),
            authenticator: self.info.authenticator.clone(),
            token: self.token.clone(),
            type_tree: self.info.type_tree.clone(),
            type_tree_getter: self.info.type_tree_getter.clone(),
            subscriptions: self.subscriptions.clone(),
            session_id: self.session_id,
            info: self.info.clone(),
        }
    }
}

/// Macro for calling a service asynchronously.
macro_rules! async_service_call {
    ($variant:ident, $m:path, $slf:ident, $message:ident, $r:ident $(, $typed:ident)?) => {{
        let node_managers = $slf.node_managers.clone();
        let info = Arc::clone(&$slf.info);
        let subscriptions = Arc::clone(&$slf.subscriptions);
        let budget = ($message.allocation_budget()).clone();
        let deadline = $r.deadline;
        let request_id = $r.request_id;
        let request_handle = $r.request_handle;
        let encoding = $r.encoding.clone();
        let span = $r.span.clone();
        let future = AdmittedFuture::new(&budget, move || async move {
            if Instant::now() >= deadline {
                drop($message);
                return Ok(Response::fault(request_handle, StatusCode::BadTimeout, request_id, &encoding));
            }
            let outcome = {
                let work = $message.map_async(move |message, _domain| async move {
                    match message {
                        RequestMessage::$variant(request) => {
                            let metadata = ($r.request_id, $r.request_handle, $r.encoding.clone());
                            let result = $m(node_managers, Request::new(request, $r, info, subscriptions)).await;
                            Ok(async_service_call!(@finish result, metadata $(, $typed)?))
                        }
                        _ => Ok(Response::fault($r.request_handle, StatusCode::BadUnknownResponse, $r.request_id, &$r.encoding)),
                    }
                });
                tokio::pin!(work);
                tokio::select! {
                    biased;
                    result = AssertUnwindSafe(work.as_mut()).catch_unwind() => Some(result),
                    _ = tokio::time::sleep_until(deadline.into()) => None,
                }
            };
            // Losing actual request work has retired before encoding any timeout response.
            match outcome {
                Some(Ok(Ok(response))) => Ok(response),
                Some(Ok(Err(error))) => Ok(Response::fault(request_handle,error.status(),request_id,&encoding)),
                Some(Err(_)) => {
                    tracing::error!(request_id, request_handle, "Node-manager service future panicked");
                    Err(opcua_types::Error::new(StatusCode::BadInternalError, "Node-manager service future panicked"))
                }
                None => Ok(Response::fault(request_handle,StatusCode::BadTimeout,request_id,&encoding)),
            }
        }.instrument(span));
        match future {
            Some(future) => HandleMessageResult::AsyncMessage(future),
            None => HandleMessageResult::SyncMessage(Err(StatusCode::BadEncodingLimitsExceeded.into())),
        }
    }};
    (@finish $result:ident, $metadata:ident, typed) => {
        match $result {
            Ok(response) => Response::encode(response.as_ref(), $metadata.0, &$metadata.2),
            Err(status) => Response::fault($metadata.1, status, $metadata.0, &$metadata.2),
        }
    };
    (@finish $result:ident, $metadata:ident) => {{
        drop($metadata);
        $result
    }};

}

pub(super) struct RequestData {
    /// Original request span; no independent task loses the channel/request context.
    pub(super) span: tracing::Span,
    /// Native receipt captured once, before producer/host queueing.
    pub(super) received_at: Instant,
    pub(super) deadline: Instant,
    pub(super) request_id: u32,
    pub(super) request_handle: u32,
    pub(super) session: Arc<RwLock<Session>>,
    pub(super) token: UserToken,
    pub(super) session_id: u32,
    pub(super) encoding: SharedDecoded<ContextOwned>,
}

impl MessageHandler {
    /// Create a new message handler.
    pub(super) fn new(
        info: Arc<ServerInfo>,
        node_managers: NodeManagers,
        subscriptions: Arc<SubscriptionCache>,
    ) -> Self {
        Self {
            node_managers,
            info,
            subscriptions,
        }
    }

    /// Handle an incoming message and return a result object.
    /// This method returns synchronously, but the returned result object
    /// may take longer to resolve.
    /// Once this returns the request will either be resolved or will have been started.
    pub(super) fn handle_message(
        &mut self,
        message: Decoded<RequestMessage>,
        data: RequestData,
    ) -> HandleMessageResult {
        match message.as_ref() {
            RequestMessage::Read(_) => {
                return async_service_call!(Read, services::read, self, message, data, typed)
            }
            RequestMessage::Browse(_) => {
                return async_service_call!(Browse, services::browse, self, message, data)
            }
            RequestMessage::BrowseNext(_) => {
                return async_service_call!(BrowseNext, services::browse_next, self, message, data)
            }
            RequestMessage::TranslateBrowsePathsToNodeIds(_) => {
                return async_service_call!(
                    TranslateBrowsePathsToNodeIds,
                    services::translate_browse_paths,
                    self,
                    message,
                    data,
                    typed
                )
            }
            RequestMessage::RegisterNodes(_) => {
                return async_service_call!(
                    RegisterNodes,
                    services::register_nodes,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::UnregisterNodes(_) => {
                return async_service_call!(
                    UnregisterNodes,
                    services::unregister_nodes,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::CreateMonitoredItems(_) => {
                return async_service_call!(
                    CreateMonitoredItems,
                    services::create_monitored_items,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::ModifyMonitoredItems(_) => {
                return async_service_call!(
                    ModifyMonitoredItems,
                    services::modify_monitored_items,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::SetMonitoringMode(_) => {
                return async_service_call!(
                    SetMonitoringMode,
                    services::set_monitoring_mode,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::DeleteMonitoredItems(_) => {
                return async_service_call!(
                    DeleteMonitoredItems,
                    services::delete_monitored_items,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::DeleteSubscriptions(_) => {
                return async_service_call!(
                    DeleteSubscriptions,
                    services::delete_subscriptions,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::HistoryRead(_) => {
                return async_service_call!(
                    HistoryRead,
                    services::history_read,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::HistoryUpdate(_) => {
                return async_service_call!(
                    HistoryUpdate,
                    services::history_update,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::Write(_) => {
                return async_service_call!(Write, services::write, self, message, data)
            }
            RequestMessage::QueryFirst(_) => {
                return async_service_call!(QueryFirst, services::query_first, self, message, data)
            }
            RequestMessage::QueryNext(_) => {
                return async_service_call!(QueryNext, services::query_next, self, message, data)
            }
            RequestMessage::Call(_) => {
                return async_service_call!(Call, services::call, self, message, data)
            }
            RequestMessage::AddNodes(_) => {
                return async_service_call!(AddNodes, services::add_nodes, self, message, data)
            }
            RequestMessage::AddReferences(_) => {
                return async_service_call!(
                    AddReferences,
                    services::add_references,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::DeleteNodes(_) => {
                return async_service_call!(
                    DeleteNodes,
                    services::delete_nodes,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::DeleteReferences(_) => {
                return async_service_call!(
                    DeleteReferences,
                    services::delete_references,
                    self,
                    message,
                    data
                )
            }
            RequestMessage::Publish(_) => {
                let request = message.try_map(|message| match message {
                    RequestMessage::Publish(request) => Ok(request),
                    _ => Err(StatusCode::BadUnknownResponse),
                });
                return match request {
                    Ok(request) => self.publish(request, data),
                    Err(status) => HandleMessageResult::SyncMessage(Ok(Response::fault(
                        data.request_handle,
                        status,
                        data.request_id,
                        &data.encoding,
                    ))),
                };
            }
            _ => (),
        }
        let response = message.map_owned(|message, _domain| {
            Ok(match message {
                RequestMessage::SetTriggering(request) => self.set_triggering(*request, data),

                RequestMessage::Republish(request) => {
                    match self.subscriptions.republish(data.session_id, &request) {
                        Ok(response) => {
                            Response::encode(response.as_ref(), data.request_id, &data.encoding)
                        }
                        Err(status) => Response::fault(
                            data.request_handle,
                            status,
                            data.request_id,
                            &data.encoding,
                        ),
                    }
                }

                RequestMessage::CreateSubscription(request) => {
                    let request = Request::new(
                        request,
                        data,
                        Arc::clone(&self.info),
                        Arc::clone(&self.subscriptions),
                    );
                    let context = request.context();
                    Response::from_result(
                        self.subscriptions.create_subscription(
                            request.session_id,
                            &request.request,
                            &context,
                        ),
                        request.request_handle,
                        request.request_id,
                        &request.encoding,
                    )
                }

                RequestMessage::ModifySubscription(request) => Response::from_result(
                    self.subscriptions
                        .modify_subscription(data.session_id, &request, &self.info),
                    data.request_handle,
                    data.request_id,
                    &data.encoding,
                ),

                RequestMessage::SetPublishingMode(request) => Response::from_result(
                    self.subscriptions
                        .set_publishing_mode(data.session_id, &request),
                    data.request_handle,
                    data.request_id,
                    &data.encoding,
                ),

                RequestMessage::TransferSubscriptions(request) => {
                    let request = Request::new(
                        request,
                        data,
                        Arc::clone(&self.info),
                        Arc::clone(&self.subscriptions),
                    );
                    let context = request.context();
                    match self.subscriptions.transfer(&request.request, &context) {
                        Ok(response) => Response::encode(
                            response.as_ref(),
                            request.request_id,
                            &request.encoding,
                        ),
                        Err(error) => Response::fault(
                            request.request_handle,
                            error.status(),
                            request.request_id,
                            &request.encoding,
                        ),
                    }
                }

                message => {
                    debug!(
                        "Message handler does not handle this kind of message {:?}",
                        message
                    );
                    Response::fault(
                        message.request_handle(),
                        StatusCode::BadServiceUnsupported,
                        data.request_id,
                        &data.encoding,
                    )
                }
            })
        });
        HandleMessageResult::SyncMessage(response)
    }

    /// Delete the subscriptions from a session.
    pub(super) async fn delete_session_subscriptions(
        &mut self,
        session_id: u32,
        session: Arc<RwLock<Session>>,
        token: UserToken,
    ) {
        let ids = self.subscriptions.get_session_subscription_ids(session_id);
        if ids.is_empty() {
            return;
        }

        let namespaces = session.read().namespaces.clone();
        let mut context = RequestContext {
            current_node_manager_index: 0,
            namespaces,
            operation_received_at: None,
            operation_deadline: None,
            session,
            session_id,
            authenticator: self.info.authenticator.clone(),
            token,
            type_tree: self.info.type_tree.clone(),
            subscriptions: self.subscriptions.clone(),
            info: self.info.clone(),
            type_tree_getter: self.info.type_tree_getter.clone(),
        };

        // Ignore the result
        if let Err(e) = services::delete_subscriptions_inner(
            self.node_managers.clone(),
            ids,
            &self.subscriptions,
            &mut context,
        )
        .await
        {
            warn!("Cleaning up session subscriptions failed: {e}");
        }
    }

    pub(super) fn get_namespaces_for_user(
        &mut self,
        session: Arc<RwLock<Session>>,
        session_id: u32,
        token: UserToken,
        namespaces: NamespaceMap,
    ) -> opcua_types::EncodingResult<NamespaceMap> {
        let ctx = RequestContext {
            current_node_manager_index: 0,
            namespaces,
            operation_received_at: None,
            operation_deadline: None,
            session,
            session_id,
            authenticator: self.info.authenticator.clone(),
            token,
            type_tree: self.info.type_tree.clone(),
            subscriptions: self.subscriptions.clone(),
            info: self.info.clone(),
            type_tree_getter: self.info.type_tree_getter.clone(),
        };
        get_namespaces_for_user(&ctx, &self.node_managers)
    }

    fn set_triggering(
        &self,
        request: SetTriggeringRequest,
        data: RequestData,
    ) -> Decoded<Response> {
        let result = self
            .subscriptions
            .set_triggering(
                data.session_id,
                request.subscription_id,
                request.triggering_item_id,
                request.links_to_add.unwrap_or_default(),
                request.links_to_remove.unwrap_or_default(),
            )
            .map(|(add_res, remove_res)| SetTriggeringResponse {
                response_header: ResponseHeader::new_good(&request.request_header),
                add_results: Some(add_res),
                add_diagnostic_infos: None,
                remove_results: Some(remove_res),
                remove_diagnostic_infos: None,
            });

        Response::from_result(result, data.request_handle, data.request_id, &data.encoding)
    }

    fn publish(
        &self,
        request: Decoded<Box<PublishRequest>>,
        data: RequestData,
    ) -> HandleMessageResult {
        let now = Utc::now();
        let now_instant = Instant::now();
        let (send, recv) = tokio::sync::oneshot::channel();
        let timeout = request.request_header.timeout_hint;
        let timeout = if timeout == 0 {
            self.info.config.publish_timeout_default_ms
        } else {
            timeout.into()
        };

        let req = PendingPublish {
            response: send,
            request_id: data.request_id,
            encoding: data.encoding.clone(),
            request,
            ack_results: None,
            deadline: now_instant + std::time::Duration::from_millis(timeout),
        };
        match self
            .subscriptions
            .enqueue_publish_request(data.session_id, &now, now_instant, req)
        {
            Ok(_) => HandleMessageResult::PublishResponse(PendingPublishRequest {
                request_id: data.request_id,
                request_handle: data.request_handle,
                recv,
                encoding: data.encoding.clone(),
            }),
            Err(e) => HandleMessageResult::SyncMessage(Ok(Response::fault(
                data.request_handle,
                e,
                data.request_id,
                &data.encoding,
            ))),
        }
    }
}

#[cfg(test)]
mod principal_context_cleanup_contract_tests {
    use super::*;
    use crate::{identity_token::IdentityToken, ServerBuilder};
    use opcua_types::{ByteString, MessageSecurityMode, NodeId};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    /// Actual request/cleanup constructors retain principal backing without another quota allocation.
    #[tokio::test]
    async fn closed_session_subscription_cleanup_clones_original_context_at_full_quota(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "ng-context-full-quota-cleanup-{}-{stamp}",
            std::process::id()
        ));
        let (server, handle) = ServerBuilder::new_anonymous(
            "full quota context cleanup",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:ng:full-quota-context-cleanup")
        .pki_dir(&directory)
        .create_sample_keypair(false)
        .build()
        .map_err(std::io::Error::other)?;
        let info = Arc::clone(handle.info());
        let budget = info.allocation_budget.clone();
        let token = UserToken::new(crate::ANONYMOUS_USER_TOKEN_ID, &budget)?;
        let namespaces = info.type_tree.read().namespaces().clone();
        let session = Arc::new(RwLock::new(
            Session::create(
                &info,
                opcua_types::session::SessionAuthenticationToken::new(
                    &NodeId::new(0, 127u32),
                    &info.allocation_budget,
                )
                .expect("fixture credential uses the original domain"),
                7,
                60_000,
                65_536,
                65_536,
                &info.base_endpoint().into(),
                opcua_crypto::SecurityPolicy::None,
                IdentityToken::ImplicitAnonymous,
                None,
                &ByteString::null(),
                &"context cleanup".into(),
                &Default::default(),
                MessageSecurityMode::None,
            )
            .expect("fixture original domain admits retained Session description"),
        ));
        session.write().activate(
            opcua_types::admission::Decoded::cloned(
                &None,
                opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
            )?,
            opcua_types::admission::Decoded::cloned(
                &ByteString::null(),
                opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
            )?,
            namespaces,
            7,
            IdentityToken::ImplicitAnonymous,
            token.clone(),
        )?;
        let encoding = info.initial_encoding_context().snapshot()?;
        let scope = opcua_types::admission::DecodeScope::new(&budget);
        scope.reserve_array::<opcua_types::ReadRequest>(1)?;
        let received_at = Instant::now();
        let request = scope
            .finish(Box::new(opcua_types::ReadRequest::default()))
            .map(|body| {
                Request::new(
                    body,
                    RequestData {
                        span: tracing::Span::none(),
                        received_at,
                        deadline: received_at + Duration::from_secs(30),
                        request_id: 1,
                        request_handle: 1,
                        session: Arc::clone(&session),
                        session_id: 7,
                        token: token.clone(),
                        encoding,
                    },
                    Arc::clone(&info),
                    Arc::clone(handle.subscriptions()),
                )
            });
        let initial = request.context();
        assert_eq!(initial.operation_received_at(), Some(received_at));
        assert_eq!(
            initial.operation_deadline(),
            Some(received_at + Duration::from_secs(30))
        );
        let response = initial
            .subscriptions
            .create_subscription(
                7,
                &opcua_types::CreateSubscriptionRequest {
                    requested_publishing_interval: 100.0,
                    requested_lifetime_count: 100,
                    requested_max_keep_alive_count: 10,
                    publishing_enabled: true,
                    ..Default::default()
                },
                &initial,
            )
            .map_err(|status| {
                opcua_types::Error::new(
                    status,
                    "Cannot prepare actual context cleanup subscription",
                )
            })?;
        assert!(response.subscription_id > 0);
        drop(initial);
        let mut handler = MessageHandler::new(
            Arc::clone(&info),
            handle.node_managers().clone(),
            Arc::clone(handle.subscriptions()),
        );
        let retired = { session.write().close() };
        retired.retire();
        let before = budget.used_bytes();
        let blocker = budget
            .reserve(budget.limit() - before)
            .ok_or("cannot fill cleanup domain")?;
        let context = request.context();
        let retained = context.clone();
        assert!(std::ptr::eq(
            token.as_ref().as_ptr(),
            context.user_token().as_ref().as_ptr()
        ));
        assert!(std::ptr::eq(
            token.as_ref().as_ptr(),
            retained.user_token().as_ref().as_ptr()
        ));
        assert_eq!(budget.used_bytes(), budget.limit());
        handler
            .delete_session_subscriptions(7, Arc::clone(&session), token.clone())
            .await;
        assert!(
            context
                .subscriptions
                .get_session_subscription_ids(7)
                .is_empty(),
            "closed-session cleanup was skipped when its original domain was full"
        );
        drop(retained);
        drop(context);
        drop(blocker);
        drop(request);
        drop(handler);
        drop(session);
        drop(token);
        drop(info);
        drop(handle);
        drop(server);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }
}
