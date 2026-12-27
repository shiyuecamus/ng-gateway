use std::{
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::session_identity::credentials::SessionCredentials;
use crate::session_identity::SessionIdentity;
use crate::{
    session::{process_unexpected_response, EndpointInfo},
    transport::core::TransportPollResult,
};
use opcua_core::{
    comms::secure_channel::{Role, SecureChannel},
    sync::RwLock,
    trace_read_lock, trace_write_lock, RequestMessage, ResponseMessage,
};
use opcua_crypto::rsa_key::PrivateKey;
use opcua_crypto::{CertificateStore, SecurityPolicy, X509};
use opcua_types::admission::Decoded;
use opcua_types::namespaces::NamespaceMap;
use opcua_types::session::SessionAuthenticationToken;
use opcua_types::{
    ByteString, CloseSecureChannelRequest, ContextOwned, Error, IntegerId, NodeId, RequestHeader,
    SecurityTokenRequestType, StatusCode,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use super::{
    admission::RequestSend,
    connect::{Connector, Transport},
    state::{Request, SecureChannelState},
};

use crate::{retry::SessionRetryPolicy, transport::tcp::TransportConfiguration};

/// Wrapper around an open secure channel
pub struct AsyncSecureChannel {
    endpoint_info: EndpointInfo,
    session_retry_policy: SessionRetryPolicy,
    pub(crate) secure_channel: Arc<RwLock<SecureChannel>>,
    certificate_store: Arc<RwLock<CertificateStore>>,
    transport_config: TransportConfiguration,
    state: Arc<SecureChannelState>,
    issue_channel_lock: tokio::sync::Mutex<()>,
    channel_lifetime: u32,

    request_send: RwLock<Option<RequestSend>>,
    encoding_context: Arc<RwLock<ContextOwned>>,
}

/// Event loop for a secure channel. This must be polled to make progress.
pub struct SecureChannelEventLoop<T> {
    transport: T,
}

impl<T: Transport + Send + Sync + 'static> SecureChannelEventLoop<T> {
    /// Poll the channel, processing any pending incoming or outgoing messages and returning the
    /// action that was taken.
    pub async fn poll(&mut self) -> TransportPollResult {
        self.transport.poll().await
    }

    /// Get the URL of the connected server.
    /// This was either the URL used to establish the connection, or the URL
    /// reported by the server in ReverseHello.
    pub fn connected_url(&self) -> &str {
        self.transport.connected_url()
    }
}

impl AsyncSecureChannel {
    pub(crate) fn make_request_header(&self, timeout: Duration) -> RequestHeader {
        self.state.make_session_request_header(timeout)
    }

    pub(crate) fn make_channel_request_header(&self, timeout: Duration) -> RequestHeader {
        self.state.make_request_header(timeout, None)
    }

    /// Get the next request handle on the channel.
    pub fn request_handle(&self) -> IntegerId {
        self.state.request_handle()
    }

    pub(crate) fn update_from_created_session(
        &self,
        expected_generation: u64,
        session_id: &NodeId,
        nonce: &ByteString,
        certificate: &ByteString,
        auth_token: &SessionAuthenticationToken,
    ) -> Result<(), StatusCode> {
        let identity = {
            let context = self.encoding_context.read();
            let identity =
                SessionIdentity::new(session_id, auth_token, context.allocation_budget())?;
            let credentials =
                SessionCredentials::new(nonce, certificate, context.allocation_budget())?;
            identity.initialize_credentials(credentials)?;
            identity
        };
        self.state
            .identity
            .publish(expected_generation, identity, || {
                let mut secure_channel = trace_write_lock!(self.secure_channel);
                secure_channel
                    .set_remote_cert_from_byte_string(certificate)
                    .map_err(|error| error.status())?;
                // Namespace indexes belong to the newly committed server session.
                let mut context = self.encoding_context.write();
                let empty = NamespaceMap::new(context.allocation_budget().clone());
                context
                    .set_namespaces(empty)
                    .map_err(|error| error.status())?;
                context.clear_dynamic_types();
                Ok(())
            })
    }

    /// Commit an activation nonce only to the original session and credential version.
    pub(crate) fn publish_activation_nonce(
        &self,
        identity: &SessionIdentity,
        expected: &SessionCredentials,
        nonce: &ByteString,
    ) -> Result<(), StatusCode> {
        let next = expected.rotate(nonce)?;
        self.state
            .identity
            .with_current(identity, || identity.replace_credentials(expected, next))
    }

    pub(crate) fn security_policy(&self) -> SecurityPolicy {
        let secure_channel = trace_read_lock!(self.secure_channel);
        secure_channel.security_policy()
    }

    /// Get the target endpoint of the secure channel.
    pub fn endpoint_info(&self) -> &EndpointInfo {
        &self.endpoint_info
    }

    /// Get the current global encoding context in use by this channel.
    pub fn encoding_context(&self) -> &RwLock<ContextOwned> {
        &self.encoding_context
    }

    /// Retain the current coherent server identity through its actual observer lifetime.
    pub fn server_session(&self) -> Option<SessionIdentity> {
        self.state.identity.load()
    }

    /// Fence one complete native subscription publication under its original session authority.
    pub(crate) fn subscription_authority<'a>(
        &'a self,
        expected: &SessionIdentity,
        deadline: Instant,
    ) -> Result<crate::session_identity::SessionAuthority<'a>, Error> {
        self.state
            .identity
            .acquire(expected, deadline)
            .map_err(|status| {
                Error::new(
                    status,
                    "Subscription publication lost its original session authority or deadline",
                )
            })
    }

    /// Publish admitted namespaces only while the original server identity and deadline remain valid.
    pub fn install_namespaces(
        &self,
        expected: &SessionIdentity,
        namespaces: NamespaceMap,
        deadline: Instant,
    ) -> Result<(), Error> {
        self.state
            .identity
            .with_current(expected, || {
                let mut context = self.encoding_context.write();
                if Instant::now() >= deadline {
                    return Err(StatusCode::BadTimeout);
                }
                context
                    .set_namespaces(namespaces)
                    .map_err(|error| error.status())
            })
            .map_err(|status| {
                Error::new(
                    status,
                    "namespace publication rejected by current session/deadline",
                )
            })
    }

    /// Check the original model identity and total deadline without creating a request header.
    pub(crate) fn ensure_model_until(
        &self,
        expected: &SessionIdentity,
        namespaces: Option<&NamespaceMap>,
        deadline: Instant,
    ) -> Result<(), StatusCode> {
        self.state.identity.with_current(expected, || {
            if let Some(namespaces) = namespaces {
                let context = self.encoding_context.read();
                if !context.namespaces().preserves_indices_of(namespaces) {
                    return Err(StatusCode::BadNodeIdInvalid);
                }
            }
            if Instant::now() >= deadline {
                return Err(StatusCode::BadTimeout);
            }
            Ok(())
        })
    }

    /// Install only the model obtained from this identity and namespace interpretation.
    pub(crate) fn install_type_model(
        &self,
        expected: &SessionIdentity,
        namespaces: &NamespaceMap,
        tree: opcua_types::custom::DataTypeTree,
        deadline: Instant,
        token: &CancellationToken,
    ) -> Result<(), StatusCode> {
        self.state.identity.with_current(expected, || {
            let mut context = self.encoding_context.write();
            if token.is_cancelled() {
                return Err(StatusCode::BadRequestCancelledByClient);
            }
            if !context.namespaces().preserves_indices_of(namespaces) {
                return Err(StatusCode::BadNodeIdInvalid);
            }
            if token.is_cancelled() {
                return Err(StatusCode::BadRequestCancelledByClient);
            }
            if Instant::now() >= deadline {
                return Err(StatusCode::BadTimeout);
            }
            context
                .set_dynamic_types(tree)
                .map_err(|error| error.status())
        })
    }

    /// Capture the original credential and request handle while its server identity is still current.
    pub(crate) fn make_session_header_until(
        &self,
        expected: &SessionIdentity,
        deadline: Instant,
    ) -> Result<RequestHeader, StatusCode> {
        self.make_session_header_with_clock(expected, deadline, Instant::now)
    }

    /// Sample the monotonic clock only after acquiring the original identity fence.
    fn make_session_header_with_clock(
        &self,
        expected: &SessionIdentity,
        deadline: Instant,
        clock: impl FnOnce() -> Instant,
    ) -> Result<RequestHeader, StatusCode> {
        self.state.identity.with_current(expected, || {
            let timeout = deadline
                .checked_duration_since(clock())
                .filter(|remaining| !remaining.is_zero())
                .ok_or(StatusCode::BadTimeout)?;
            let mut header = self
                .state
                .make_request_header(timeout, Some(expected.authentication_token()));
            // A finite sub-millisecond budget must not become the no-timeout wire sentinel.
            header.timeout_hint = timeout
                .as_millis()
                .saturating_add(u128::from(timeout.subsec_nanos() % 1_000_000 != 0))
                .min(u128::from(u32::MAX)) as u32;
            Ok(header)
        })
    }

    pub(crate) fn begin_session_creation(&self) -> Result<u64, StatusCode> {
        self.state.identity.begin_creation()
    }

    pub(crate) fn clear_session(&self) {
        self.state.identity.clear();
    }

    pub(crate) fn make_session_close_header(
        &self,
        timeout: Duration,
        identity: &SessionIdentity,
    ) -> RequestHeader {
        self.state
            .make_request_header(timeout, Some(identity.authentication_token()))
    }

    pub(crate) fn clear_session_if_current(&self, identity: &SessionIdentity) -> bool {
        self.state.identity.clear_if_current(identity)
    }

    pub(crate) fn has_session(&self) -> bool {
        self.state.identity.is_some()
    }

    pub(crate) fn read_own_private_key(&self) -> Option<PrivateKey> {
        let cert_store = trace_read_lock!(self.certificate_store);
        cert_store.read_own_private_key().ok()
    }

    pub(crate) fn read_own_certificate(&self) -> Option<X509> {
        let cert_store = trace_read_lock!(self.certificate_store);
        cert_store.read_own_cert().ok()
    }

    pub(crate) fn certificate_store(&self) -> &RwLock<CertificateStore> {
        &self.certificate_store
    }
}

impl AsyncSecureChannel {
    /// Create a new client secure channel.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        certificate_store: Arc<RwLock<CertificateStore>>,
        endpoint_info: EndpointInfo,
        session_retry_policy: SessionRetryPolicy,
        ignore_clock_skew: bool,
        transport_config: TransportConfiguration,
        channel_lifetime: u32,
        encoding_context: Arc<RwLock<ContextOwned>>,
    ) -> Self {
        let secure_channel = Arc::new(RwLock::new(SecureChannel::new(
            certificate_store.clone(),
            Role::Client,
            encoding_context.clone(),
        )));

        Self {
            transport_config,
            issue_channel_lock: tokio::sync::Mutex::new(()),
            state: Arc::new(SecureChannelState::new(
                ignore_clock_skew,
                secure_channel.clone(),
            )),
            endpoint_info,
            secure_channel,
            certificate_store,
            session_retry_policy,
            request_send: Default::default(),
            channel_lifetime,
            encoding_context,
        }
    }

    /// Send a message on the secure channel, and wait for a response.
    pub async fn send(
        &self,
        request: impl Into<RequestMessage>,
        timeout: Duration,
    ) -> Result<Decoded<ResponseMessage>, Error> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(StatusCode::BadTimeout)?;
        self.send_until(request, deadline).await
    }

    /// Send with one absolute deadline, including security-token renewal and queueing.
    pub async fn send_until(
        &self,
        request: impl Into<RequestMessage>,
        deadline: Instant,
    ) -> Result<Decoded<ResponseMessage>, Error> {
        self.prepare_until(request, deadline).await?.send().await
    }

    /// Bind admission and security readiness without entering the writer queue.
    pub(crate) async fn prepare_until(
        &self,
        request: impl Into<RequestMessage>,
        deadline: Instant,
    ) -> Result<Request, Error> {
        if Instant::now() >= deadline {
            return Err(StatusCode::BadTimeout.into());
        }
        let sender = self.request_send.read().clone();
        let Some(send) = sender else {
            return Err(StatusCode::BadNotConnected.into());
        };

        let request = request.into();
        if !request
            .request_header()
            .authentication_token
            .is_admitted_by(self.encoding_context.read().allocation_budget())
        {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        // Admit the ordinary payload before it waits behind token renewal.
        let request = Request::new(
            request,
            send.clone(),
            deadline.saturating_duration_since(Instant::now()),
        )?
        .with_deadline(deadline);
        if Instant::now() >= deadline {
            return Err(StatusCode::BadTimeout.into());
        }

        self.prepare_encoded_until(request, deadline).await
    }

    /// Serialize only admission to the original writer queue against server-session
    /// replacement. Response I/O must never hold the session publication mutex.
    pub(crate) fn submit_session_request(
        &self,
        expected: &SessionIdentity,
        request: Request,
    ) -> Result<
        impl std::future::Future<Output = Result<Decoded<ResponseMessage>, Error>> + Send,
        StatusCode,
    > {
        self.state
            .identity
            .with_current(expected, || request.enqueue())
    }

    /// Send a native admitted DTO without detaching its original owner during encoding.
    pub(crate) async fn send_admitted_until(
        &self,
        request: Decoded<RequestMessage>,
        deadline: Instant,
    ) -> Result<Decoded<ResponseMessage>, Error> {
        if Instant::now() >= deadline {
            return Err(StatusCode::BadTimeout.into());
        }
        let send = self
            .request_send
            .read()
            .clone()
            .ok_or(StatusCode::BadNotConnected)?;
        let request = Request::admitted(
            request,
            send,
            deadline.saturating_duration_since(Instant::now()),
        )?
        .with_deadline(deadline);
        self.prepare_encoded_until(request, deadline)
            .await?
            .send()
            .await
    }

    async fn prepare_encoded_until(
        &self,
        request: Request,
        deadline: Instant,
    ) -> Result<Request, Error> {
        if Instant::now() >= deadline {
            return Err(StatusCode::BadTimeout.into());
        }
        let send = self
            .request_send
            .read()
            .clone()
            .ok_or(StatusCode::BadNotConnected)?;
        let should_renew_security_token = {
            let secure_channel = trace_read_lock!(self.secure_channel);
            secure_channel.should_renew_security_token()
        };

        if should_renew_security_token {
            // Grab the lock, then check again whether we should renew the secure channel,
            // this avoids renewing it multiple times if the client sends many requests in quick
            // succession.
            // Also, if the channel is currently being renewed, we need to wait for the new security token.
            let guard = tokio::time::timeout_at(deadline.into(), self.issue_channel_lock.lock())
                .await
                .map_err(|_| StatusCode::BadTimeout)?;
            if Instant::now() >= deadline {
                return Err(StatusCode::BadTimeout.into());
            }
            let should_renew_security_token = {
                let secure_channel = trace_read_lock!(self.secure_channel);
                secure_channel.should_renew_security_token()
            };

            if should_renew_security_token {
                let request = self
                    .state
                    .begin_issue_or_renew_secure_channel(
                        SecurityTokenRequestType::Renew,
                        self.channel_lifetime,
                        deadline.saturating_duration_since(Instant::now()),
                        send.clone(),
                    )?
                    .with_deadline(deadline);

                let resp = request.send().await?;

                if !matches!(resp.as_ref(), ResponseMessage::OpenSecureChannel(_)) {
                    return Err(Error::new(
                        process_unexpected_response(&resp),
                        "OpenSecureChannel response rejected",
                    ));
                }
            }

            drop(guard);
        }

        Ok(request)
    }

    /// Attempt to establish a connection using this channel, returning an event loop
    /// for polling the connection.
    pub async fn connect<T: Connector>(
        &self,
        connector: &T,
    ) -> Result<SecureChannelEventLoop<T::Transport>, Error> {
        let retired = self.request_send.write().take();
        drop(retired);
        let mut backoff = self.session_retry_policy.new_backoff();
        loop {
            match self.connect_no_retry(connector).await {
                Ok(event_loop) => {
                    break Ok(event_loop);
                }
                Err(s) => {
                    let Some(delay) = backoff.next() else {
                        break Err(s);
                    };

                    tokio::time::sleep(delay).await
                }
            }
        }
    }

    /// Connect to the server without attempting to retry if it fails.
    pub async fn connect_no_retry<T: Connector>(
        &self,
        connector: &T,
    ) -> Result<SecureChannelEventLoop<T::Transport>, Error> {
        {
            let mut secure_channel = trace_write_lock!(self.secure_channel);
            secure_channel.clear_security_token();
        }

        let (mut transport, send) = self.create_transport(connector).await?;

        let request = self.state.begin_issue_or_renew_secure_channel(
            SecurityTokenRequestType::Issue,
            self.channel_lifetime,
            Duration::from_secs(30),
            send.clone(),
        )?;

        let request_fut = request.send();
        tokio::pin!(request_fut);

        // Temporarily poll the transport task while we're waiting for a response.
        let resp = loop {
            tokio::select! {
                r = &mut request_fut => break r?,
                r = transport.poll() => {
                    if let TransportPollResult::Closed(e) = r {
                        return Err(Error::new(e,"Transport closed while opening secure channel"));
                    }
                }
            }
        };

        let retired = self.request_send.write().replace(send);
        drop(retired);
        if !matches!(resp.as_ref(), ResponseMessage::OpenSecureChannel(_)) {
            return Err(Error::new(
                process_unexpected_response(&resp),
                "OpenSecureChannel response rejected",
            ));
        }

        Ok(SecureChannelEventLoop { transport })
    }

    async fn create_transport<T: Connector>(
        &self,
        connector: &T,
    ) -> Result<(T::Transport, RequestSend), Error> {
        debug!("Connect");
        let security_policy =
            SecurityPolicy::from_str(self.endpoint_info.endpoint.security_policy_uri.as_ref())
                .map_err(|_| StatusCode::BadSecurityPolicyRejected)?;

        if security_policy == SecurityPolicy::Unknown {
            error!(
                "connect, security policy \"{}\" is unknown",
                self.endpoint_info.endpoint.security_policy_uri.as_ref()
            );
            Err(StatusCode::BadSecurityPolicyRejected.into())
        } else {
            let (cert, key) = {
                let certificate_store = trace_write_lock!(self.certificate_store);
                (
                    certificate_store.read_own_cert().ok(),
                    certificate_store.read_own_private_key().ok(),
                )
            };

            {
                let mut secure_channel = trace_write_lock!(self.secure_channel);
                secure_channel.set_private_key(key);
                secure_channel.set_cert(cert);
                secure_channel.set_security_policy(security_policy);
                secure_channel.set_security_mode(self.endpoint_info.endpoint.security_mode);
                secure_channel.set_remote_cert_from_byte_string(
                    &self.endpoint_info.endpoint.server_certificate,
                )?;
                debug!("Security policy = {:?}", security_policy);
                debug!(
                    "Security mode = {:?}",
                    self.endpoint_info.endpoint.security_mode
                );
            }

            let (send, recv) = RequestSend::new(
                self.transport_config.max_pending_service_requests,
                self.transport_config.max_pending_publish_requests,
                Arc::clone(&self.encoding_context),
            )?;
            let transport = connector
                .connect(self.state.clone(), recv, self.transport_config.clone())
                .await?;

            Ok((transport, send))
        }
    }

    /// Close the secure channel, optionally wait for the channel to close.
    pub async fn close_channel(&self, deadline: Instant) -> Result<(), Error> {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|value| !value.is_zero())
            .ok_or(StatusCode::BadTimeout)?;
        let mut header = self.state.make_request_header(remaining, None);
        header.timeout_hint = remaining
            .as_nanos()
            .div_ceil(1_000_000)
            .min(u32::MAX as u128) as u32;
        let msg = CloseSecureChannelRequest {
            request_header: header,
        };
        let sender = self.request_send.read().clone();
        if let Some(sender) = sender {
            Request::new(msg, sender, remaining)?
                .with_deadline(deadline)
                .send_no_response()
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "channel_peer_tests.rs"]
mod peer_tests;

#[cfg(test)]
#[path = "item_result_peer_tests.rs"]
mod item_result_peer_tests;
