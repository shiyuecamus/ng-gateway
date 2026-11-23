use crate::connections::ConnectionControl;
use opcua_core::messages::OutboundMessage;
use opcua_types::admission::shared::SharedDecoded;
use opcua_types::admission::DecodeScope;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use super::pending::{PendingLane, PendingResponses};
use futures::{future::Either, StreamExt};
use ng_gateway_runtime::admission::future::AdmittedFuture;
use opcua_core::{
    messages::response::ServiceResponse, trace_read_lock, trace_write_lock, RequestMessage,
};
use tracing::{debug, debug_span, error, trace, warn};

use super::response::Response;
use opcua_core::{
    comms::{
        secure_channel::SecureChannel, security_header::SecurityHeader, tcp_types::ErrorMessage,
    },
    config::Config,
    handle::AtomicHandle,
    sync::RwLock,
};
use opcua_crypto::{CertificateStore, SecurityPolicy};
use opcua_types::admission::Decoded;
use opcua_types::{
    ChannelSecurityToken, DateTime, FindServersResponse, GetEndpointsResponse, MessageSecurityMode,
    OpenSecureChannelRequest, OpenSecureChannelResponse, ResponseHeader, SecurityTokenRequestType,
    ServiceFault, StatusCode,
};
use tokio_util::sync::CancellationToken;
use tracing_futures::Instrument;

use crate::{
    authenticator::UserToken,
    info::ServerInfo,
    node_manager::NodeManagers,
    subscriptions::SubscriptionCache,
    transport::{
        receive::Request,
        tcp::{TcpTransport, TransportPollResult},
        Connector,
    },
};

use super::{
    instance::Session,
    manager::{activate_session, close_session, SessionManager},
    message_handler::{MessageHandler, RequestData},
};

/// Master type managing a single connection.
pub(crate) struct SessionController {
    channel: SecureChannel,
    transport: TcpTransport,
    secure_channel_state: SecureChannelState,
    session_manager: Arc<RwLock<SessionManager>>,
    certificate_store: Arc<RwLock<CertificateStore>>,
    message_handler: MessageHandler,
    pending_messages: PendingResponses,
    info: Arc<ServerInfo>,
    deadline: Instant,
}

enum RequestProcessResult {
    Ok,
    Close,
}

pub(crate) struct SessionStarter<T> {
    connector: T,
    info: Arc<ServerInfo>,
    session_manager: Arc<RwLock<SessionManager>>,
    certificate_store: Arc<RwLock<CertificateStore>>,
    node_managers: NodeManagers,
    subscriptions: Arc<SubscriptionCache>,
    pending_messages: PendingResponses,
}

impl<T: Connector> SessionStarter<T> {
    pub(crate) fn new(
        connector: T,
        info: Arc<ServerInfo>,
        session_manager: Arc<RwLock<SessionManager>>,
        certificate_store: Arc<RwLock<CertificateStore>>,
        node_managers: NodeManagers,
        subscriptions: Arc<SubscriptionCache>,
    ) -> opcua_types::EncodingResult<Self> {
        let pending_messages = PendingResponses::new(
            &info.allocation_budget,
            info.config.limits.max_pending_service_calls,
            info.config.limits.max_sessions,
            info.config
                .limits
                .subscriptions
                .max_pending_publish_requests,
        )?;
        Ok(Self {
            connector,
            info,
            session_manager,
            certificate_store,
            node_managers,
            subscriptions,
            pending_messages,
        })
    }

    pub(crate) async fn run(
        self,
        control: SharedDecoded<ConnectionControl>,
        on_connect: impl FnOnce(StatusCode) + Send,
    ) {
        let token = CancellationToken::new();
        let span = tracing::info_span!("Establish TCP channel");
        let fut = self
            .connector
            .connect(self.info.clone(), token.clone())
            .instrument(span.clone());
        tokio::pin!(fut);
        let transport = tokio::select! {
            biased;
            _ = control.closed() => {
                token.cancel();
                let _ = fut.await;
                return;
            }
            r = &mut fut => {
                match r {
                    Ok(t) => {
                        on_connect(StatusCode::Good);
                        t
                    },
                    Err(e) => {
                        on_connect(e);
                        span.in_scope(|| {
                            tracing::error!("Connection failed while waiting for channel to be established: {e}");
                        });
                        return;
                    }
                }
            }
        };

        let controller = SessionController::new(
            transport,
            self.session_manager,
            self.certificate_store,
            self.info,
            self.node_managers,
            self.subscriptions,
            self.pending_messages,
        );
        controller.run(control).await
    }
}

impl SessionController {
    fn new(
        transport: TcpTransport,
        session_manager: Arc<RwLock<SessionManager>>,
        certificate_store: Arc<RwLock<CertificateStore>>,
        info: Arc<ServerInfo>,
        node_managers: NodeManagers,
        subscriptions: Arc<SubscriptionCache>,
        pending_messages: PendingResponses,
    ) -> Self {
        let channel = SecureChannel::new(
            certificate_store.clone(),
            opcua_core::comms::secure_channel::Role::Server,
            Arc::clone(&transport.encoding_context),
        );

        Self {
            channel,
            transport,
            secure_channel_state: SecureChannelState::new(info.secure_channel_id_handle.clone()),
            session_manager,
            certificate_store,
            message_handler: MessageHandler::new(info.clone(), node_managers, subscriptions),
            deadline: Instant::now()
                + Duration::from_secs(info.config.tcp_config.hello_timeout as u64),
            info,
            pending_messages,
        }
    }

    async fn run(mut self, control: SharedDecoded<ConnectionControl>) {
        let mut close_seen = false;
        loop {
            let resp_fut = if self.pending_messages.is_empty() {
                Either::Left(futures::future::pending::<
                    Option<opcua_types::EncodingResult<Decoded<Response>>>,
                >())
            } else {
                Either::Right(self.pending_messages.next())
            };

            tokio::select! {
                biased;
                // An elapsed deadline must not starve the final transport drain.
                _ = tokio::time::sleep_until(self.deadline.into()), if !self.transport.is_closing() => {
                    warn!("Connection timed out, closing");
                    self.fatal_error(StatusCode::BadTimeout, "Connection timeout");
                }
                _ = control.closed(), if !close_seen => {
                    close_seen = true;
                    self.fatal_error(StatusCode::BadServerHalted, "Server stopped");
                }
                msg = resp_fut => {
                    let msg = match msg {
                        Some(Ok(x)) => x,
                        Some(Err(e)) => {
                            error!("Unexpected error in message handler: {e}");
                            self.fatal_error(e.status(), "Pending service future failed");
                            continue;
                        }
                        // Cannot happen, pending_messages is non-empty or this future never returns.
                        None => unreachable!(),
                    };
                    self.response_metrics(msg.as_ref());

                    if let Err(e) = msg.try_map(|response| response.enqueue(&mut self.transport, &mut self.channel)).map(|_| ()) {
                        error!("Failed to send response: {e}");
                        self.fatal_error(e, "Encoding error");
                    }
                }
                res = self.transport.poll(&mut self.channel) => {
                    match res {
                        TransportPollResult::IncomingMessage(req) => {
                            if matches!(self.process_request(req).await, RequestProcessResult::Close) {
                                self.transport.set_closing();
                            }
                        }
                        TransportPollResult::RecoverableError(s, id, handle) => {
                            warn!("Non-fatal transport error: {s}, with request id {id}, request handle {handle}");
                            if matches!(self.process_service_result(Ok(ServiceFault::new(handle, s)), handle, id), RequestProcessResult::Close) {
                                self.fatal_error(StatusCode::BadEncodingError, "Cannot encode recoverable transport fault");
                            }
                        }
                        TransportPollResult::Error(s) => {
                            if self.transport.is_closing() {
                                break;
                            }
                            error!("Fatal transport error: {s}");
                            self.fatal_error(s, "Transport error");
                        }
                        TransportPollResult::Closed => break,
                        _ => (),
                    }
                }
            }
        }
    }

    fn response_metrics(&self, msg: &Response) {
        if self.info.diagnostics.enabled {
            let status = msg.status();
            if status.is_bad() {
                self.info.diagnostics.inc_rejected_requests();
                if matches!(
                    status,
                    StatusCode::BadSessionIdInvalid
                        | StatusCode::BadSecurityChecksFailed
                        | StatusCode::BadUserAccessDenied
                ) {
                    self.info.diagnostics.inc_security_rejected_requests();
                }
            }
        }
    }

    fn fatal_error(&mut self, err: StatusCode, msg: &str) {
        if !self.transport.is_closing() {
            if let Err(status) = self
                .transport
                .enqueue_error(ErrorMessage::new(err, msg), &self.channel)
            {
                error!(%status, "Native error frame could not be admitted; closing association");
            }
        }
        self.transport.set_closing();
    }

    async fn process_request(&mut self, req: Decoded<Request>) -> RequestProcessResult {
        let span = debug_span!(
            "Incoming request",
            request_id = req.request_id,
            request_type = %req.message.type_name(),
            request_handle = req.message.request_handle(),
        );

        let id = req.request_id;
        match &req.message {
            RequestMessage::OpenSecureChannel(r) => {
                let _h = span.enter();
                let res = self.open_secure_channel(
                    &req.chunk_info.security_header,
                    self.transport.client_protocol_version,
                    r,
                    id,
                );
                if res.is_ok() {
                    self.deadline = self.channel.token_renewal_deadline();
                } else {
                    self.info.diagnostics.inc_rejected_requests();
                    self.info.diagnostics.inc_security_rejected_requests();
                }
                match res {
                    Ok(r) => match r.try_map(|response| {
                        response.enqueue(&mut self.transport, &mut self.channel)
                    }) {
                        Ok(_) => RequestProcessResult::Ok,
                        Err(e) => {
                            error!("Failed to send open secure channel response: {e}");
                            RequestProcessResult::Close
                        }
                    },
                    Err(e) => {
                        let _ = self.process_service_result(
                            Ok(ServiceFault::new(&r.request_header, e)),
                            r.request_header.request_handle,
                            id,
                        );
                        RequestProcessResult::Close
                    }
                }
            }

            RequestMessage::CloseSecureChannel(_r) => RequestProcessResult::Close,

            RequestMessage::CreateSession(request) => {
                let _h = span.enter();
                let mut mgr = trace_write_lock!(self.session_manager);
                let res = mgr.create_session(&mut self.channel, &self.certificate_store, request);
                drop(mgr);
                let response = match res {
                    Ok(response) => response.map_owned(|value, _| {
                        Ok(Response::encode(&value, id, &self.channel.context()))
                    }),
                    Err(status) => Ok(Response::fault(
                        request.request_header.request_handle,
                        status,
                        id,
                        &self.channel.context(),
                    )),
                };
                let response = match response {
                    Ok(response) => response,
                    Err(error) => Response::fault(
                        request.request_header.request_handle,
                        error.status(),
                        id,
                        &self.channel.context(),
                    ),
                };
                self.response_metrics(response.as_ref());
                match response
                    .try_map(|response| response.enqueue(&mut self.transport, &mut self.channel))
                {
                    Ok(_) => RequestProcessResult::Ok,
                    Err(error) => {
                        error!(%error, "CreateSession response encoding failed");
                        RequestProcessResult::Close
                    }
                }
            }

            RequestMessage::ActivateSession(request) => {
                let res = activate_session(
                    &self.session_manager,
                    &mut self.channel,
                    request,
                    &mut self.message_handler,
                )
                .instrument(span.clone())
                .await;
                let _h = span.enter();
                let response = match res {
                    Ok(response) => match response.map_owned(|value, _| {
                        Ok(Response::encode(&value, id, &self.channel.context()))
                    }) {
                        Ok(response) => response,
                        Err(error) => Response::fault(
                            request.request_header.request_handle,
                            error.status(),
                            id,
                            &self.channel.context(),
                        ),
                    },
                    Err(status) => Response::fault(
                        request.request_header.request_handle,
                        status,
                        id,
                        &self.channel.context(),
                    ),
                };
                self.response_metrics(response.as_ref());
                match response
                    .try_map(|response| response.enqueue(&mut self.transport, &mut self.channel))
                {
                    Ok(_) => RequestProcessResult::Ok,
                    Err(error) => {
                        error!(%error, "ActivateSession response encoding failed");
                        RequestProcessResult::Close
                    }
                }
            }

            RequestMessage::CloseSession(request) => {
                let res = close_session(
                    &self.session_manager,
                    &mut self.channel,
                    &mut self.message_handler,
                    request,
                )
                .instrument(span.clone())
                .await;
                let _h = span.enter();
                self.process_service_result(res, request.request_header.request_handle, id)
            }
            RequestMessage::GetEndpoints(request) => {
                // TODO some of the arguments in the request are ignored
                //  localeIds - list of locales to use for human readable strings (in the endpoint descriptions)

                // TODO audit - generate event for failed service invocation

                let _h = span.enter();
                let scope = DecodeScope::new(self.channel.context().allocation_budget());
                let result = self
                    .info
                    .endpoints(&request.endpoint_url, &request.profile_uris, &scope)
                    .map(|endpoints| GetEndpointsResponse {
                        response_header: ResponseHeader::new_good(&request.request_header),
                        endpoints,
                    })
                    .map_err(|error| error.status());
                self.process_service_result(result, request.request_header.request_handle, id)
            }
            RequestMessage::FindServers(request) => {
                let _h = span.enter();
                let desc = self.info.config.application_description();
                let mut servers = vec![desc];

                // TODO endpoint URL

                // TODO localeids, filter out servers that do not support locale ids

                // Filter servers that do not have a matching application uri
                if let Some(ref server_uris) = request.server_uris {
                    if !server_uris.is_empty() {
                        // Filter the servers down
                        servers.retain(|server| server_uris.contains(&server.application_uri));
                    }
                }

                let servers = Some(servers);

                self.process_service_result(
                    Ok(FindServersResponse {
                        response_header: ResponseHeader::new_good(&request.request_header),
                        servers,
                    }),
                    request.request_header.request_handle,
                    id,
                )
            }
            RequestMessage::FindServersOnNetwork(request) => {
                let _h = span.enter();
                self.process_service_result(
                    Ok(ServiceFault::new(
                        &request.request_header,
                        StatusCode::BadServiceUnsupported,
                    )),
                    request.request_header.request_handle,
                    id,
                )
            }
            RequestMessage::RegisterServer(request) => {
                let _h = span.enter();
                self.process_service_result(
                    Ok(ServiceFault::new(
                        &request.request_header,
                        StatusCode::BadServiceUnsupported,
                    )),
                    request.request_header.request_handle,
                    id,
                )
            }
            RequestMessage::RegisterServer2(request) => {
                let _h = span.enter();
                self.process_service_result(
                    Ok(ServiceFault::new(
                        &request.request_header,
                        StatusCode::BadServiceUnsupported,
                    )),
                    request.request_header.request_handle,
                    id,
                )
            }

            message => {
                let _h = span.enter();
                let now = Instant::now();
                let mgr = trace_read_lock!(self.session_manager);
                let session =
                    mgr.find_by_token(message.request_header().authentication_token.as_ref());
                drop(mgr);

                let (session_id, session, user_token) =
                    match Self::validate_request(session, &self.channel) {
                        Ok(s) => s,
                        Err(e) => {
                            self.info.diagnostics.inc_rejected_requests();
                            self.info.diagnostics.inc_security_rejected_requests();
                            return self.process_service_result(
                                Ok(ServiceFault::new(message.request_header(), e)),
                                message.request_handle(),
                                id,
                            );
                        }
                    };

                debug!("Received request on session {session_id}");

                let deadline = {
                    let timeout = message.request_header().timeout_hint;
                    let max_timeout = self.info.config.max_timeout_ms;
                    let timeout = if max_timeout == 0 {
                        timeout
                    } else if timeout == 0 {
                        max_timeout
                    } else {
                        max_timeout.min(timeout)
                    };
                    if timeout == 0 {
                        // Just set some huge value. A request taking a day can probably
                        // be safely canceled...
                        now + Duration::from_secs(60 * 60 * 24)
                    } else {
                        now + Duration::from_millis(timeout.into())
                    }
                };
                let request_handle = message.request_handle();

                // Snapshot namespace meanings before spawning any producer, in the association's domain.
                let response_context = self.channel.context().snapshot();
                let response_context = match response_context {
                    Ok(context) => context,
                    Err(error) => {
                        self.fatal_error(error.status(), "Response context admission failed");
                        return RequestProcessResult::Close;
                    }
                };
                let lane = if matches!(&req.message, RequestMessage::Publish(_)) {
                    PendingLane::Publish
                } else {
                    PendingLane::Service
                };
                let permit = match self.pending_messages.admit(lane) {
                    Ok(permit) => permit,
                    Err(status) => {
                        // Retire refused input before allocating its resource fault.
                        drop(req);
                        if self.info.diagnostics.enabled {
                            self.info.diagnostics.inc_rejected_requests();
                        }
                        let response =
                            Response::fault(request_handle, status, id, &response_context);
                        return match response.try_map(|response| {
                            response.enqueue(&mut self.transport, &mut self.channel)
                        }) {
                            Ok(_) => RequestProcessResult::Ok,
                            Err(error) => {
                                error!(%error, "Failed to send pending-service admission fault");
                                RequestProcessResult::Close
                            }
                        };
                    }
                };
                let request_data = RequestData {
                    span: span.clone(),
                    received_at: now,
                    deadline,
                    request_id: id,
                    request_handle: req.message.request_handle(),
                    session,
                    token: user_token,
                    session_id,
                    encoding: response_context.clone(),
                };
                let envelope_bytes = req.envelope_bytes;
                let (envelope, message) = match req.partition(envelope_bytes, |request| {
                    (request.chunk_info, request.message)
                }) {
                    Ok(parts) => parts,
                    Err(status) => {
                        drop(permit);
                        self.fatal_error(status, "Incoming request ownership transfer failed");
                        return RequestProcessResult::Close;
                    }
                };
                drop(envelope);
                match self.message_handler.handle_message(message, request_data) {
                    super::message_handler::HandleMessageResult::AsyncMessage(future) => {
                        match permit.commit(future) {
                            Ok(()) => RequestProcessResult::Ok,
                            Err(error) => {
                                self.fatal_error(
                                    error.status(),
                                    "Pending service publication failed",
                                );
                                RequestProcessResult::Close
                            }
                        }
                    }
                    super::message_handler::HandleMessageResult::SyncMessage(s) => {
                        drop(permit);
                        let s = match s {
                            Ok(response) => response,
                            Err(error) => Response::fault(
                                request_handle,
                                error.status(),
                                id,
                                &response_context,
                            ),
                        };
                        debug!(
                            status_code = %s.as_ref().status(),
                            "Sending response of type {}", s.as_ref().response_name()
                        );
                        self.response_metrics(s.as_ref());

                        if let Err(e) = s
                            .try_map(|response| {
                                response.enqueue(&mut self.transport, &mut self.channel)
                            })
                            .map(|_| ())
                        {
                            error!("Failed to send response: {e}");
                            return RequestProcessResult::Close;
                        }
                        RequestProcessResult::Ok
                    }
                    super::message_handler::HandleMessageResult::PublishResponse(resp) => {
                        let budget = response_context.allocation_budget().clone();
                        let Some(future) = AdmittedFuture::new(&budget, move || resp.recv()) else {
                            drop(permit);
                            self.fatal_error(
                                StatusCode::BadEncodingLimitsExceeded,
                                "Pending Publish future admission failed",
                            );
                            return RequestProcessResult::Close;
                        };
                        match permit.commit(future) {
                            Ok(()) => RequestProcessResult::Ok,
                            Err(error) => {
                                self.fatal_error(
                                    error.status(),
                                    "Pending Publish publication failed",
                                );
                                RequestProcessResult::Close
                            }
                        }
                    }
                }
            }
        }
    }

    fn process_service_result(
        &mut self,
        res: Result<impl ServiceResponse, StatusCode>,
        request_handle: u32,
        request_id: u32,
    ) -> RequestProcessResult {
        let response =
            Response::from_result(res, request_handle, request_id, &self.channel.context());
        self.response_metrics(response.as_ref());
        if let Err(e) =
            response.try_map(|response| response.enqueue(&mut self.transport, &mut self.channel))
        {
            error!("Failed to send request response: {e}");
            RequestProcessResult::Close
        } else {
            RequestProcessResult::Ok
        }
    }

    fn validate_request(
        session: Option<Arc<RwLock<Session>>>,
        channel: &SecureChannel,
    ) -> Result<(u32, Arc<RwLock<Session>>, UserToken), StatusCode> {
        let Some(session) = session else {
            return Err(StatusCode::BadSessionIdInvalid);
        };

        let (id, user_token) = {
            let session_lock = trace_read_lock!(session);
            let token = session_lock.validate_activated()?;
            session_lock.validate_secure_channel_id(channel.secure_channel_id())?;
            session_lock.validate_timed_out()?;
            (session_lock.session_id_numeric(), token.clone())
        };
        Ok((id, session, user_token))
    }

    fn open_secure_channel(
        &mut self,
        security_header: &SecurityHeader,
        client_protocol_version: u32,
        request: &OpenSecureChannelRequest,
        request_id: u32,
    ) -> Result<Decoded<Response>, StatusCode> {
        let security_header = match security_header {
            SecurityHeader::Asymmetric(security_header) => security_header,
            _ => {
                error!("Secure channel request message does not have asymmetric security header");
                return Err(StatusCode::BadUnexpectedError);
            }
        };

        // Must compare protocol version to the one from HELLO
        if request.client_protocol_version != client_protocol_version {
            error!(
                "Client sent a different protocol version than it did in the HELLO - {} vs {}",
                request.client_protocol_version, client_protocol_version
            );
            return Ok(Response::fault(
                request.request_header.request_handle,
                StatusCode::BadProtocolVersionUnsupported,
                request_id,
                &self.channel.context(),
            ));
        }

        // Test the request type
        let secure_channel_id = match request.request_type {
            SecurityTokenRequestType::Issue => {
                trace!("Request type == Issue");
                // check to see if renew has been called before or not
                if self.secure_channel_state.renew_count > 0 {
                    error!("Asked to issue token on session that has called renew before");
                }
                self.secure_channel_state.create_secure_channel_id()
            }
            SecurityTokenRequestType::Renew => {
                trace!("Request type == Renew");

                // Check for a duplicate nonce. It is invalid for the renew to use the same nonce
                // as was used for last issue/renew. It doesn't matter when policy is none.
                if self.channel.security_policy() != SecurityPolicy::None
                    && request.client_nonce.as_ref() == self.channel.remote_nonce()
                {
                    error!("Client reused a nonce for a renew");
                    return Ok(Response::fault(
                        request.request_header.request_handle,
                        StatusCode::BadNonceInvalid,
                        request_id,
                        &self.channel.context(),
                    ));
                }

                // check to see if the secure channel has been issued before or not
                if !self.secure_channel_state.issued {
                    error!("Asked to renew token on session that has never issued token");
                    return Err(StatusCode::BadUnexpectedError);
                }
                self.secure_channel_state.renew_count += 1;
                self.channel.secure_channel_id()
            }
        };

        // Check the requested security mode
        debug!("Message security mode == {:?}", request.security_mode);
        if matches!(request.security_mode, MessageSecurityMode::Invalid) {
            error!("Security mode is invalid");
            return Ok(Response::fault(
                request.request_header.request_handle,
                StatusCode::BadSecurityModeRejected,
                request_id,
                &self.channel.context(),
            ));
        }

        // Process the request

        // Create a new secure channel info
        let security_mode = request.security_mode;
        self.channel.set_security_mode(security_mode);
        self.channel
            .set_remote_cert_from_byte_string(&security_header.sender_certificate)?;

        let revised_lifetime = self
            .info
            .config
            .max_secure_channel_token_lifetime_ms
            .min(request.requested_lifetime);

        self.channel.create_random_nonce()?;
        let security_token = ChannelSecurityToken {
            channel_id: secure_channel_id,
            token_id: self.secure_channel_state.create_token_id(),
            created_at: DateTime::now(),
            revised_lifetime,
        };
        self.channel
            .install_security_token(security_token.clone(), &request.client_nonce)?;
        self.secure_channel_state.issued = true;

        let response = OpenSecureChannelResponse {
            response_header: ResponseHeader::new_good(&request.request_header),
            server_protocol_version: 0,
            security_token,
            server_nonce: self.channel.local_nonce_as_byte_string(),
        };
        Ok(Response::encode(
            &response,
            request_id,
            &self.channel.context(),
        ))
    }
}

struct SecureChannelState {
    // Issued flag
    issued: bool,
    // Renew count, debugging
    renew_count: usize,
    // Last secure channel id
    secure_channel_id: Arc<AtomicHandle>,
    /// Last token id number
    last_token_id: u32,
}

impl SecureChannelState {
    fn new(handle: Arc<AtomicHandle>) -> SecureChannelState {
        SecureChannelState {
            secure_channel_id: handle,
            issued: false,
            renew_count: 0,
            last_token_id: 0,
        }
    }

    fn create_secure_channel_id(&mut self) -> u32 {
        self.secure_channel_id.next()
    }

    fn create_token_id(&mut self) -> u32 {
        self.last_token_id += 1;
        self.last_token_id
    }
}
