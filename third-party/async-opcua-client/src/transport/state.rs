use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use opcua_types::admission::Decoded;
use tokio::time::timeout_at;
use tracing::{debug, trace};

use crate::session_identity::SessionIdentitySlot;
use crate::transport::{
    admission::{reply::ReplySender, RequestAdmission, RequestResponse, RequestSend},
    OutgoingMessage,
};
use arc_swap::ArcSwap;
use opcua_core::messages::OutboundMessage;
use opcua_core::{
    comms::secure_channel::SecureChannel, handle::AtomicHandle, messages::body::MessageBody,
    sync::RwLock, trace_write_lock, RequestMessage, ResponseMessage,
};
use opcua_types::session::SessionAuthenticationToken;
use opcua_types::{
    DateTime, DiagnosticBits, Error, IntegerId, OpenSecureChannelRequest,
    OpenSecureChannelResponse, RequestHeader, SecurityTokenRequestType, StatusCode,
};

/// The state of the secure channel used by the transport.
pub struct SecureChannelState {
    /// Time offset between the client and the server.
    client_offset: ArcSwap<chrono::Duration>,
    /// Ignore clock skew between the client and the server.
    ignore_clock_skew: bool,
    /// Secure channel information
    secure_channel: Arc<RwLock<SecureChannel>>,
    /// Identity and authentication token always belong to the same admitted response.
    pub(super) identity: SessionIdentitySlot,
    /// The next handle to assign to a request
    request_handle: AtomicHandle,
}

pub(crate) struct Request {
    payload: MessageBody,
    sender: RequestSend,
    timeout: std::time::Duration,
    deadline: Option<Instant>,
    /// Retained after the caller is cancelled until the native owner exits.
    admission: RequestAdmission,
}

impl Request {
    pub(crate) fn new(
        payload: impl Into<RequestMessage>,
        sender: RequestSend,
        timeout: Duration,
    ) -> Result<Self, StatusCode> {
        let payload = payload.into();
        let admission = sender.admit(&payload)?;
        let encoded = MessageBody::new(&payload, &sender.encoding_context.read());
        // Retire the source DTO before any error can release its count admission.
        drop(payload);
        let payload = encoded.map_err(|error| error.status())?;
        Ok(Self {
            payload,
            sender,
            timeout,
            deadline: None,
            admission,
        })
    }

    pub(crate) fn admitted(
        payload: Decoded<RequestMessage>,
        sender: RequestSend,
        timeout: Duration,
    ) -> Result<Self, StatusCode> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            payload.allocation_budget(),
            sender.encoding_context.read().allocation_budget(),
        ) {
            return Err(StatusCode::BadInvalidArgument);
        }
        let admission = sender.admit(payload.as_ref())?;
        let encoded = MessageBody::new(payload.as_ref(), &sender.encoding_context.read());
        drop(payload);
        let payload = encoded.map_err(|error| error.status())?;
        Ok(Self {
            payload,
            sender,
            timeout,
            deadline: None,
            admission,
        })
    }

    /// Preserve the caller's absolute deadline through queue and transport stages.
    pub(crate) fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    fn deadline(&self) -> Result<Instant, StatusCode> {
        self.deadline
            .or_else(|| Instant::now().checked_add(self.timeout))
            .filter(|deadline| *deadline > Instant::now())
            .ok_or(StatusCode::BadTimeout)
    }

    pub(super) async fn send_no_response(self) -> Result<(), StatusCode> {
        let deadline = self.deadline()?;
        self.sender.enqueue(OutgoingMessage {
            request: self.payload,
            callback: None,
            deadline,
            admission: self.admission,
        })
    }

    /// Queue exactly once synchronously. The reply observer owns the original
    /// count reservation and absolute deadline independently of the authority lock.
    pub(crate) fn enqueue(
        self,
    ) -> Result<
        impl std::future::Future<Output = Result<Decoded<ResponseMessage>, Error>> + Send,
        StatusCode,
    > {
        let request_handle = self.payload.request_handle();
        let deadline = self.deadline()?;
        let (reply, receive) = ReplySender::new(self.admission.clone())?;
        self.sender.enqueue(OutgoingMessage {
            request: self.payload,
            callback: Some(reply),
            deadline,
            admission: self.admission,
        })?;
        Ok(async move {
            let RequestResponse { result, admission } = timeout_at(deadline.into(), receive)
                .await
                .map_err(|_| StatusCode::BadTimeout)?
                .map_err(|_| StatusCode::BadConnectionClosed)?;
            drop(admission);
            result.map_err(|error| error.with_request_handle(request_handle))
        })
    }

    pub(crate) async fn send(self) -> Result<Decoded<ResponseMessage>, Error> {
        let handle = self.payload.request_handle();
        self.enqueue()
            .map_err(|status| Error::from(status).with_request_handle(handle))?
            .await
    }
}

impl SecureChannelState {
    const FIRST_REQUEST_HANDLE: u32 = 1;

    pub(super) fn new(ignore_clock_skew: bool, secure_channel: Arc<RwLock<SecureChannel>>) -> Self {
        SecureChannelState {
            client_offset: ArcSwap::new(Arc::new(chrono::Duration::zero())),
            ignore_clock_skew,
            secure_channel,
            identity: SessionIdentitySlot::default(),
            request_handle: AtomicHandle::new(Self::FIRST_REQUEST_HANDLE),
        }
    }

    pub(super) fn begin_issue_or_renew_secure_channel(
        &self,
        request_type: SecurityTokenRequestType,
        requested_lifetime: u32,
        timeout: Duration,
        sender: RequestSend,
    ) -> Result<Request, StatusCode> {
        trace!("issue_or_renew_secure_channel({:?})", request_type);

        let (security_mode, security_policy, client_nonce) = {
            let mut secure_channel = trace_write_lock!(self.secure_channel);
            let client_nonce = secure_channel.security_policy().random_nonce();
            secure_channel.set_local_nonce(client_nonce.as_ref())?;
            (
                secure_channel.security_mode(),
                secure_channel.security_policy(),
                client_nonce,
            )
        };

        debug!("Making secure channel request");
        debug!("security_mode = {:?}", security_mode);
        debug!("security_policy = {:?}", security_policy);

        let request = OpenSecureChannelRequest {
            request_header: self.make_request_header(timeout, None),
            client_protocol_version: 0,
            request_type,
            security_mode,
            client_nonce,
            requested_lifetime,
        };

        Request::new(request, sender, timeout)
    }

    pub(super) fn set_client_offset(&self, offset: chrono::Duration) {
        // This is not strictly speaking thread safe, but it doesn't really matter in this case,
        // the assumption is that this is only called from a single thread at once.
        self.client_offset
            .store(Arc::new(**self.client_offset.load() + offset));
        debug!("Client offset set to {}", self.client_offset);
    }

    pub(super) fn end_issue_or_renew_secure_channel(
        &self,
        response: &OpenSecureChannelResponse,
    ) -> Result<(), StatusCode> {
        // Extract the security token from the response.
        let mut security_token = response.security_token.clone();

        // When ignoring clock skew, we calculate the time offset between the client and the
        // server and use that offset to compensate for the difference in time when setting
        // the timestamps in the request headers and when decoding timestamps in messages
        // received from the server.
        if self.ignore_clock_skew && !response.response_header.timestamp.is_null() {
            let offset = response.response_header.timestamp - DateTime::now();
            // Make sure to apply the offset to the security token in the current response.
            security_token.created_at = security_token.created_at - offset;
            // Update the client offset by adding the new offset. When the secure channel is
            // renewed its already using the client offset calculated when issuing the secure
            // channel and only needs to be updated to accommodate any additional clock skew.
            self.set_client_offset(offset);
        }

        debug!("Setting transport's security token");
        {
            let mut secure_channel = trace_write_lock!(self.secure_channel);
            secure_channel.set_client_offset(**self.client_offset.load());
            secure_channel.install_security_token(security_token, &response.server_nonce)?;
        }
        Ok(())
    }

    /// Construct a request header for the session. All requests after create session are expected
    /// to supply an authentication token.
    pub(super) fn make_session_request_header(&self, timeout: Duration) -> RequestHeader {
        self.identity
            .with_token(|token| self.make_request_header(timeout, token))
    }

    pub(super) fn make_request_header(
        &self,
        timeout: Duration,
        token: Option<&SessionAuthenticationToken>,
    ) -> RequestHeader {
        RequestHeader {
            authentication_token: token.cloned().unwrap_or_default(),
            timestamp: DateTime::now_with_offset(**self.client_offset.load()),
            request_handle: self.request_handle.next(),
            return_diagnostics: DiagnosticBits::empty(),
            timeout_hint: timeout.as_millis().min(u32::MAX as u128) as u32,
            ..Default::default()
        }
    }

    pub(super) fn request_handle(&self) -> IntegerId {
        self.request_handle.next()
    }

    /// Get a reference to the secure channel.
    pub fn secure_channel(&self) -> &RwLock<SecureChannel> {
        &self.secure_channel
    }
}
