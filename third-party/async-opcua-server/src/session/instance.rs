use opcua_types::session::SessionAuthenticationToken;
use std::time::{Duration, Instant};

use opcua_types::admission::{cloning::AdmittedClone, DecodeScope, Decoded};
use parking_lot::Mutex;
use tracing::error;

use super::{
    continuation_points::{ContinuationPoint, ContinuationRegistry},
    manager::next_session_id,
};
use crate::{
    authenticator::UserToken,
    identity_token::IdentityToken,
    info::ServerInfo,
    node_manager::{BrowseContinuationPoint, QueryContinuationPoint},
};
use opcua_crypto::{SecurityPolicy, X509};
use opcua_types::{
    ApplicationDescription, ByteString, MessageSecurityMode, NodeId, StatusCode, UAString,
};

/// An instance of an OPC-UA session.
pub struct Session {
    /// Last completely activated namespace snapshot, retained for session cleanup after disconnect.
    pub(crate) namespaces: opcua_types::namespaces::NamespaceMap,
    /// The session identifier
    session_id: NodeId,
    /// For convenience, the integer form of the session ID.
    session_id_numeric: u32,
    /// Security policy
    security_policy: SecurityPolicy,
    /// Secure channel id
    secure_channel_id: u32,
    /// Client's certificate
    client_certificate: Option<X509>,
    /// Authentication token for the session
    pub(super) authentication_token: SessionAuthenticationToken,
    /// Session nonce
    session_nonce: Decoded<ByteString>,
    /// Original-domain retained endpoint, name and application description.
    description: Decoded<SessionDescription>,
    /// Session timeout
    session_timeout: Duration,
    /// User identity token
    user_identity: IdentityToken,
    /// Session's preferred locale ids
    locale_ids: Decoded<Option<Vec<UAString>>>,
    /// Negotiated max request message size
    max_request_message_size: u32,
    /// Negotiated max response message size
    max_response_message_size: u32,
    /// Message security mode. Set on the channel, but cached here.
    message_security_mode: MessageSecurityMode,
    /// Time of last service request.
    activity: Mutex<SessionActivity>,
    /// Continuation points for browse.
    pub(crate) browse_continuation_points: ContinuationRegistry<BrowseContinuationPoint>,
    /// Continuation points for history.
    pub(crate) history_continuation_points: ContinuationRegistry<ContinuationPoint>,
    /// Continuation points for querying.
    pub(crate) query_continuation_points: ContinuationRegistry<QueryContinuationPoint>,
    /// User token.
    user_token: Option<UserToken>,
    /// Whether the session has been closed.
    is_closed: bool,
}

#[must_use = "Retire provider captures after releasing Session and SessionManager locks"]
pub(crate) struct SessionContinuationRetirement {
    browse: ContinuationRegistry<BrowseContinuationPoint>,
    history: ContinuationRegistry<ContinuationPoint>,
    query: ContinuationRegistry<QueryContinuationPoint>,
}

impl SessionContinuationRetirement {
    /// All custom provider destructors run at the caller's explicit unlocked boundary.
    pub(crate) fn retire(self) {
        let Self {
            browse,
            history,
            query,
        } = self;
        drop((browse, history, query));
    }
}

struct SessionDescription {
    endpoint_url: UAString,
    session_name: UAString,
    application_description: ApplicationDescription,
}

struct SessionActivity {
    last_request: Instant,
    deadline: Instant,
}

impl Session {
    /// Create a new session object.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create(
        info: &ServerInfo,
        authentication_token: SessionAuthenticationToken,
        secure_channel_id: u32,
        session_timeout: u64,
        max_request_message_size: u32,
        max_response_message_size: u32,
        endpoint_url: &UAString,
        security_policy: SecurityPolicy,
        user_identity: IdentityToken,
        client_certificate: Option<X509>,
        session_nonce: &ByteString,
        session_name: &UAString,
        application_description: &ApplicationDescription,
        message_security_mode: MessageSecurityMode,
    ) -> opcua_types::EncodingResult<Self> {
        if !authentication_token.is_admitted_by(&info.allocation_budget) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let session_nonce =
            Decoded::cloned(session_nonce, DecodeScope::new(&info.allocation_budget))?;
        let scope = DecodeScope::new(&info.allocation_budget);
        let description = SessionDescription {
            endpoint_url: endpoint_url.try_clone(&scope)?,
            session_name: session_name.try_clone(&scope)?,
            application_description: application_description.try_clone(&scope)?,
        };
        let description = scope.finish(description);
        let timeout = if session_timeout == 0 {
            info.config.max_session_timeout_ms
        } else {
            session_timeout
        };
        let timeout = Duration::from_millis(timeout);
        let now = Instant::now();
        let deadline = now.checked_add(timeout).ok_or(StatusCode::BadOutOfRange)?;
        let (session_id, session_id_numeric) = next_session_id();
        Ok(Self {
            namespaces: opcua_types::namespaces::NamespaceMap::new(info.allocation_budget.clone()),
            session_id,
            session_id_numeric,
            security_policy,
            secure_channel_id,
            client_certificate,
            authentication_token,
            session_nonce,
            description,
            session_timeout: timeout,
            activity: Mutex::new(SessionActivity {
                last_request: now,
                deadline,
            }),
            user_identity,
            locale_ids: DecodeScope::new(&info.allocation_budget).finish(None),
            max_request_message_size,
            max_response_message_size,
            browse_continuation_points: ContinuationRegistry::new(
                &info.allocation_budget,
                info.config.limits.max_browse_continuation_points,
            ),
            history_continuation_points: ContinuationRegistry::new(
                &info.allocation_budget,
                info.config.limits.max_history_continuation_points,
            ),
            query_continuation_points: ContinuationRegistry::new(
                &info.allocation_budget,
                info.config.limits.max_query_continuation_points,
            ),
            user_token: None,
            message_security_mode,
            is_closed: false,
        })
    }

    /// Check whether this session has timed out and return the appropriate error if it has.
    pub(crate) fn validate_timed_out(&self) -> Result<(), StatusCode> {
        let now = Instant::now();
        let mut activity = self.activity.lock();
        let elapsed = now.saturating_duration_since(activity.last_request);
        if activity.deadline < now {
            error!(elapsed_ms = elapsed.as_millis(), "Session timeout elapsed");
            return Err(StatusCode::BadSessionIdInvalid);
        }
        let deadline = now
            .checked_add(self.session_timeout)
            .ok_or(StatusCode::BadOutOfRange)?;
        activity.last_request = now;
        activity.deadline = deadline;
        Ok(())
    }

    /// Read the actual checked expiry without allocating or reviving expired activity.
    pub fn deadline(&self) -> Instant {
        self.activity.lock().deadline
    }

    /// Check whether this session is validated and return the appropriate error if not.
    pub(crate) fn validate_activated(&self) -> Result<&UserToken, StatusCode> {
        // Unlikely, but this protects against race conditions where the
        // session is removed from the session cache after it has been retrieved for a service call,
        // but before it has been locked.
        if self.is_closed {
            return Err(StatusCode::BadSessionClosed);
        }
        if let Some(token) = &self.user_token {
            Ok(token)
        } else {
            Err(StatusCode::BadSessionNotActivated)
        }
    }

    /// Check whether this session is associated with the secure channel given by
    /// `secure_channel_id` and return the appropriate error fi not.
    pub(crate) fn validate_secure_channel_id(
        &self,
        secure_channel_id: u32,
    ) -> Result<(), StatusCode> {
        if secure_channel_id != self.secure_channel_id {
            Err(StatusCode::BadSecureChannelIdInvalid)
        } else {
            Ok(())
        }
    }

    /// Activate the session.
    pub(crate) fn activate(
        &mut self,
        locale_ids: Decoded<Option<Vec<UAString>>>,
        server_nonce: Decoded<ByteString>,
        namespaces: opcua_types::namespaces::NamespaceMap,
        secure_channel_id: u32,
        identity: IdentityToken,
        user_token: UserToken,
    ) -> opcua_types::EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            server_nonce.allocation_budget(),
            self.namespaces.allocation_budget(),
        ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            locale_ids.allocation_budget(),
            self.namespaces.allocation_budget(),
        ) || !user_token.is_admitted_by(self.namespaces.allocation_budget())
            || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                namespaces.allocation_budget(),
                self.namespaces.allocation_budget(),
            )
        {
            return Err(opcua_types::Error::new(
                StatusCode::BadInvalidArgument,
                "Session activation principal or namespaces belong to another domain",
            ));
        }
        self.namespaces = namespaces;
        self.user_token = Some(user_token);
        self.secure_channel_id = secure_channel_id;
        self.session_nonce = server_nonce;
        self.user_identity = identity;
        self.locale_ids = locale_ids;
        Ok(())
    }

    pub(crate) fn close(&mut self) -> SessionContinuationRetirement {
        self.is_closed = true;
        SessionContinuationRetirement {
            browse: self.browse_continuation_points.take_all(),
            history: self.history_continuation_points.take_all(),
            query: self.query_continuation_points.take_all(),
        }
    }

    /// Get the session ID of this session, this is known to the client, and is what they
    /// use to refer to this session.
    ///
    /// Note: Do not use this for access control, instead you should almost always use the
    /// `UserToken` to refer to the _user_, rather than the session.
    pub fn session_id(&self) -> &NodeId {
        &self.session_id
    }

    /// Get the endpoint this session was created on.
    pub fn endpoint_url(&self) -> &UAString {
        &self.description.endpoint_url
    }

    /// Get the client certificate, if it is set.
    pub fn client_certificate(&self) -> Option<&X509> {
        self.client_certificate.as_ref()
    }

    /// Get the session nonce.
    pub fn session_nonce(&self) -> &ByteString {
        &self.session_nonce
    }

    /// Whether this session is activated.
    pub fn is_activated(&self) -> bool {
        self.user_token.is_some() && !self.is_closed
    }

    /// Get the secure channel ID of this session.
    pub fn secure_channel_id(&self) -> u32 {
        self.secure_channel_id
    }

    /// Get the application description of the client that created this session.
    pub fn application_description(&self) -> &ApplicationDescription {
        &self.description.application_description
    }

    /// Get the user token, if set. This will be present if the session
    /// is activated.
    pub fn user_token(&self) -> Option<&UserToken> {
        self.user_token.as_ref()
    }

    /// Get the message security mode used by this session.
    pub fn message_security_mode(&self) -> MessageSecurityMode {
        self.message_security_mode
    }

    /// Get a numeric representation of the session ID.
    pub fn session_id_numeric(&self) -> u32 {
        self.session_id_numeric
    }

    /// Get the negotiated max request message size.
    pub fn max_request_message_size(&self) -> u32 {
        self.max_request_message_size
    }

    /// Get the negotiated max response message size.
    pub fn max_response_message_size(&self) -> u32 {
        self.max_response_message_size
    }

    /// Get the name of this session as set by the client.
    pub fn session_name(&self) -> &str {
        self.description.session_name.as_ref()
    }

    /// Get the security policy URI of this session.
    pub fn security_policy_uri(&self) -> &str {
        self.security_policy.to_uri()
    }
}
