use crate::session_identity::credentials::SessionCredentials;
use crate::session_identity::SessionIdentity;
use opcua_types::admission::{cloning::AdmittedClone, DecodeScope, Decoded};
use opcua_types::session::SessionAuthenticationToken;
use opcua_types::session::SessionNonce;
use std::{
    fmt,
    time::{Duration, Instant},
};

use opcua_core::{
    comms::url::hostname_from_url, sync::RwLock, trace_read_lock, trace_write_lock, ResponseMessage,
};
use opcua_crypto::rsa_key::PrivateKey;
use opcua_crypto::{self, random, CertificateStore, LegacyEncryptedSecret, SecurityPolicy, X509};
use opcua_types::extension_object::ExtensionObject;
use opcua_types::{
    ActivateSessionRequest, ActivateSessionResponse, AnonymousIdentityToken,
    ApplicationDescription, ByteString, CancelRequest, CancelResponse, CloseSessionRequest,
    CloseSessionResponse, CreateSessionRequest, CreateSessionResponse, EndpointDescription, Error,
    IntegerId, IssuedIdentityToken, MessageSecurityMode, SignatureData, SignedSoftwareCertificate,
    StatusCode, UAString, UserNameIdentityToken, UserTokenType, X509IdentityToken,
};
use tracing::error;

use crate::{
    session::{
        process_service_result, process_unexpected_response,
        request_builder::{builder_base, builder_error, RequestHeaderBuilder},
    },
    AsyncSecureChannel, IdentityToken, Session, UARequest,
};

#[derive(Clone)]
/// Sends a [`CreateSessionRequest`] to the server, returning the session id of the created
/// session. Internally, the session will store the authentication token which is used for requests
/// subsequent to this call.
///
/// See OPC UA Part 4 - Services 5.6.2 for complete description of the service and error responses.
///
/// Note that in order to use the session you will need to store the auth token and
/// use that in subsequent requests.
///
/// Note: Avoid calling this on sessions managed by the [`Session`] type. Session creation
/// is handled automatically as part of connect/reconnect logic.
pub struct CreateSession<'a> {
    client_description: ApplicationDescription,
    server_uri: UAString,
    endpoint_url: UAString,
    session_name: UAString,
    client_certificate: Option<X509>,
    session_timeout: f64,
    max_response_message_size: u32,
    certificate_store: &'a RwLock<CertificateStore>,
    endpoint: &'a EndpointDescription,
    nonce_length: usize,

    header: RequestHeaderBuilder,
}

builder_base!(CreateSession<'a>);

impl<'a> CreateSession<'a> {
    /// Create a new `CreateSession` request on the given session.
    ///
    /// Crate private since there is no way to safely use this.
    pub(crate) fn new(session: &'a Session) -> Self {
        Self {
            endpoint_url: session.endpoint_info().endpoint.endpoint_url.clone(),
            server_uri: UAString::null(),
            client_description: session.application_description.clone(),
            session_name: session.session_name.clone(),
            client_certificate: session.channel.read_own_certificate(),
            endpoint: &session.endpoint_info().endpoint,
            certificate_store: session.channel.certificate_store(),
            session_timeout: session.session_timeout,
            max_response_message_size: 0,
            nonce_length: session.session_nonce_length,
            header: RequestHeaderBuilder {
                header: session
                    .channel
                    .make_channel_request_header(session.request_timeout),
                timeout: session.request_timeout,
                session_id: session.session_id(),
            },
        }
    }

    /// Create a new `CreateSession` request with the given data.
    pub fn new_manual(
        certificate_store: &'a RwLock<CertificateStore>,
        endpoint: &'a EndpointDescription,
        session_id: u32,
        timeout: Duration,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            endpoint_url: UAString::null(),
            server_uri: UAString::null(),
            client_description: ApplicationDescription::default(),
            session_name: UAString::null(),
            client_certificate: None,
            session_timeout: 0.0,
            max_response_message_size: 0,
            certificate_store,
            endpoint,
            nonce_length: 32,
            header: RequestHeaderBuilder::new(
                session_id,
                timeout,
                SessionAuthenticationToken::default(),
                request_handle,
            ),
        }
    }

    /// Set the client description.
    pub fn client_description(mut self, desc: impl Into<ApplicationDescription>) -> Self {
        self.client_description = desc.into();
        self
    }

    /// Set the server URI.
    pub fn server_uri(mut self, server_uri: impl Into<UAString>) -> Self {
        self.server_uri = server_uri.into();
        self
    }

    /// Set the target endpoint URL.
    pub fn endpoint_url(mut self, endpoint_url: impl Into<UAString>) -> Self {
        self.endpoint_url = endpoint_url.into();
        self
    }

    /// Set the session name.
    pub fn session_name(mut self, session_name: impl Into<UAString>) -> Self {
        self.session_name = session_name.into();
        self
    }

    /// Set the client certificate.
    pub fn client_certificate(mut self, client_certificate: X509) -> Self {
        self.client_certificate = Some(client_certificate);
        self
    }

    /// Load the client certificate from the certificate store.
    pub fn client_cert_from_store(mut self, certificate_store: &RwLock<CertificateStore>) -> Self {
        let cert_store = trace_read_lock!(certificate_store);
        self.client_certificate = cert_store.read_own_cert().ok();
        self
    }

    /// Set the timeout for the session.
    pub fn session_timeout(mut self, session_timeout: f64) -> Self {
        self.session_timeout = session_timeout;
        self
    }

    /// Set the requested maximum response message size.
    pub fn max_response_message_size(mut self, max_response_message_size: u32) -> Self {
        self.max_response_message_size = max_response_message_size;
        self
    }

    /// Set the length of the client nonce used to generate this request.
    pub fn nonce_length(mut self, nonce_length: usize) -> Self {
        self.nonce_length = nonce_length;
        self
    }
}

impl UARequest for CreateSession<'_> {
    type Out = CreateSessionResponse;

    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let generation = channel.begin_session_creation()?;
            let client_nonce = SessionNonce::generate(self.nonce_length, random::bytes)?;
            let request_scope =
                DecodeScope::new(channel.encoding_context().read().allocation_budget());

            let request = CreateSessionRequest {
                request_header: self.header.header,
                client_description: self.client_description,
                server_uri: self.server_uri,
                endpoint_url: self.endpoint_url,
                session_name: self.session_name,
                client_nonce: ByteString::from(client_nonce.as_ref()),
                client_certificate: self
                    .client_certificate
                    .as_ref()
                    .map(|value| ByteString::copy_from(value.as_der(), &request_scope))
                    .transpose()?
                    .unwrap_or_default(),
                requested_session_timeout: self.session_timeout,
                max_response_message_size: self.max_response_message_size,
            };
            let response = channel.send(request, self.header.timeout).await?;

            response
                .try_map(|response| {
                    if let ResponseMessage::CreateSession(response) = response {
                        tracing::debug!("create_session, success");
                        process_service_result(&response.response_header)?;

                        let security_policy = channel.security_policy();

                        if security_policy != SecurityPolicy::None {
                            // The original channel certificate cannot be replaced by a valid different session certificate.
                            if response.server_certificate != self.endpoint.server_certificate {
                                return Err(StatusCode::BadCertificateInvalid);
                            }
                            if let Ok(server_certificate) = opcua_crypto::X509::from_byte_string(
                                &response.server_certificate,
                                DecodeScope::new(
                                    channel.encoding_context().read().allocation_budget(),
                                ),
                            ) {
                                // Validate server certificate against hostname and application_uri
                                let hostname =
                                    hostname_from_url(self.endpoint.endpoint_url.as_ref())
                                        .map_err(|_| StatusCode::BadUnexpectedError)?;
                                let application_uri = self.endpoint.server.application_uri.as_ref();

                                let certificate_store = trace_write_lock!(self.certificate_store);
                                certificate_store.validate_application_instance_cert(
                                    &server_certificate,
                                    security_policy,
                                    Some(&hostname),
                                    Some(application_uri),
                                )?;

                                opcua_crypto::verify_signature_data(
                                    &response.server_signature,
                                    DecodeScope::new(
                                        channel.encoding_context().read().allocation_budget(),
                                    ),
                                    security_policy,
                                    &server_certificate,
                                    self.client_certificate
                                        .as_ref()
                                        .ok_or(StatusCode::BadCertificateInvalid)?,
                                    client_nonce.as_ref(),
                                )?;
                            } else {
                                return Err(StatusCode::BadCertificateInvalid);
                            }
                        }

                        channel.update_from_created_session(
                            generation,
                            &response.session_id,
                            &response.server_nonce,
                            &response.server_certificate,
                            &response.authentication_token,
                        )?;

                        Ok(*response)
                    } else {
                        tracing::error!("create_session failed");
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

/// Sends an [`ActivateSessionRequest`] to the server to activate the session tied to
/// the secure channel.
///
/// See OPC UA Part 4 - Services 5.6.3 for complete description of the service and error responses.
///
/// Note: Avoid calling this on sessions managed by the [`Session`] type. Session activation
/// is handled automatically as part of connect/reconnect logic.
pub struct ActivateSession<'a> {
    identity: SessionIdentity,
    identity_token: IdentityToken,
    private_key: Option<PrivateKey>,
    locale_ids: Vec<UAString>,
    client_software_certificates: Vec<SignedSoftwareCertificate>,
    endpoint: &'a EndpointDescription,

    header: RequestHeaderBuilder,
}

impl fmt::Debug for ActivateSession<'_> {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("ActivateSession")
            .finish_non_exhaustive()
    }
}

builder_base!(ActivateSession<'a>);

impl<'a> ActivateSession<'a> {
    /// Create a new `ActivateSession` request.
    ///
    /// Captures the original native identity before retaining asynchronous authentication work.
    pub fn new(session: &'a Session) -> Result<Self, Error> {
        let identity = session
            .server_session()
            .ok_or(StatusCode::BadSessionIdInvalid)?;
        Ok(Self {
            identity,
            identity_token: session.endpoint_info().user_identity_token.clone(),
            private_key: session.channel.read_own_private_key(),
            locale_ids: session
                .endpoint_info()
                .preferred_locales
                .iter()
                .map(UAString::from)
                .collect(),
            client_software_certificates: Vec::new(),
            endpoint: &session.endpoint_info().endpoint,
            header: RequestHeaderBuilder::new_from_session(session),
        })
    }

    /// Set the identity token.
    pub fn identity_token(mut self, identity_token: IdentityToken) -> Self {
        self.identity_token = identity_token;
        self
    }

    /// Set the client private key.
    pub fn private_key(mut self, private_key: PrivateKey) -> Self {
        self.private_key = Some(private_key);
        self
    }

    /// Set the requested list of locales.
    pub fn locale_ids(mut self, locale_ids: Vec<UAString>) -> Self {
        self.locale_ids = locale_ids;
        self
    }

    /// Add a requested locale with the given ID.
    pub fn locale_id(mut self, locale_id: impl Into<UAString>) -> Self {
        self.locale_ids.push(locale_id.into());
        self
    }

    /// Set the client software certificates.
    pub fn client_software_certificates(
        mut self,
        certificates: Vec<SignedSoftwareCertificate>,
    ) -> Self {
        self.client_software_certificates = certificates;
        self
    }

    /// Add a client software certificate.
    pub fn client_software_certificate(mut self, certificate: SignedSoftwareCertificate) -> Self {
        self.client_software_certificates.push(certificate);
        self
    }

    async fn user_identity_token(
        &self,
        scope: &DecodeScope,
        remote_nonce: &[u8],
        remote_certificate_bytes: &[u8],
        remote_cert: &Option<X509>,
        security_mode: MessageSecurityMode,
        channel_security_policy: SecurityPolicy,
    ) -> Result<(ExtensionObject, SignatureData), Error> {
        let user_token_type = match &self.identity_token {
            IdentityToken::Anonymous => UserTokenType::Anonymous,
            IdentityToken::UserName(_, _) => UserTokenType::UserName,
            IdentityToken::X509(_, _) => UserTokenType::Certificate,
            IdentityToken::IssuedToken(_) => UserTokenType::IssuedToken,
        };
        let Some(policy) = self.endpoint.find_policy(user_token_type) else {
            builder_error!(
                self,
                "Cannot find user token type {:?} for this endpoint, cannot connect",
                user_token_type
            );
            return Err(Error::new(
                StatusCode::BadSecurityPolicyRejected,
                format!(
                    "Cannot find user token type {user_token_type:?} for this endpoint, cannot connect"
                ),
            ));
        };
        let security_policy = if policy.security_policy_uri.is_empty() {
            channel_security_policy
        } else {
            SecurityPolicy::from_uri(policy.security_policy_uri.as_ref())
        };

        if security_policy == SecurityPolicy::Unknown {
            error!("Unknown security policy {}", policy.security_policy_uri);
            return Err(Error::new(
                StatusCode::BadSecurityPolicyRejected,
                format!("Unknown security policy {}", policy.security_policy_uri),
            ));
        }

        match &self.identity_token {
            IdentityToken::Anonymous => {
                let token = ExtensionObject::build(scope.child()?, |scope| {
                    Ok(AnonymousIdentityToken {
                        policy_id: policy.policy_id.try_clone(scope)?,
                    })
                })?;
                Ok((token, SignatureData::null()))
            }
            IdentityToken::UserName(user, password) => {
                let token = ExtensionObject::build(scope.child()?, |scope| {
                    let secret = LegacyEncryptedSecret::encrypt(
                        scope,
                        channel_security_policy,
                        security_mode,
                        policy,
                        remote_nonce,
                        remote_cert,
                        password.0.as_bytes(),
                    )?;
                    Ok(UserNameIdentityToken {
                        policy_id: secret.policy,
                        user_name: UAString::copy_from(user, scope)?,
                        password: secret.secret,
                        encryption_algorithm: secret.encryption_algorithm,
                    })
                })?;
                Ok((token, SignatureData::null()))
            }
            IdentityToken::X509(cert, private_key) => {
                if remote_certificate_bytes.is_empty() {
                    return Err(Error::new(
                        StatusCode::BadCertificateInvalid,
                        "X509 login requires a server certificate",
                    ));
                }
                let signature = scope.adopt(opcua_crypto::create_signature_data(
                    private_key,
                    scope.child()?,
                    security_policy,
                    remote_certificate_bytes,
                    remote_nonce,
                )?)?;
                let token = ExtensionObject::build(scope.child()?, |scope| {
                    let certificate_data = ByteString::copy_from(cert.as_der(), scope)?;
                    Ok(X509IdentityToken {
                        policy_id: policy.policy_id.try_clone(scope)?,
                        certificate_data,
                    })
                })?;
                Ok((token, signature))
            }
            IdentityToken::IssuedToken(source) => {
                let domain = scope.child()?.finish(());
                let issued = source
                    .0
                    .get_issued_token(domain.allocation_budget())
                    .await?;
                if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                    issued.allocation_budget(),
                    domain.allocation_budget(),
                ) {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                        "Issued token source replaced the allocation domain",
                    ));
                }
                let token = ExtensionObject::build(scope.child()?, |scope| {
                    let secret = LegacyEncryptedSecret::encrypt(
                        scope,
                        channel_security_policy,
                        security_mode,
                        policy,
                        remote_nonce,
                        remote_cert,
                        issued.as_ref(),
                    )?;
                    Ok(IssuedIdentityToken {
                        policy_id: secret.policy,
                        encryption_algorithm: secret.encryption_algorithm,
                        token_data: secret.secret,
                    })
                })?;
                Ok((token, SignatureData::null()))
            }
        }
    }

    async fn build_request(
        self,
        channel: &AsyncSecureChannel,
        identity: &SessionIdentity,
        credentials: &SessionCredentials,
        deadline: Instant,
    ) -> Result<Decoded<ActivateSessionRequest>, Error> {
        let scope = {
            let context = channel.encoding_context().read();
            DecodeScope::new(context.allocation_budget())
        };
        let (security_policy, message_security_mode) = {
            let secure_channel = trace_read_lock!(channel.secure_channel);
            (
                secure_channel.security_policy(),
                secure_channel.security_mode(),
            )
        };
        let remote_cert = if matches!(
            self.identity_token,
            IdentityToken::UserName(_, _) | IdentityToken::IssuedToken(_)
        ) && !credentials.certificate().is_null_or_empty()
        {
            Some(
                X509::from_byte_string(credentials.certificate(), scope.child()?)
                    .map_err(|error| error.status())?,
            )
        } else {
            None
        };
        let (user_identity_token, user_token_signature) = self
            .user_identity_token(
                &scope,
                credentials.nonce(),
                credentials.certificate().as_ref(),
                &remote_cert,
                message_security_mode,
                security_policy,
            )
            .await?;
        let client_signature = match security_policy {
            SecurityPolicy::None => SignatureData::null(),
            _ => {
                let Some(client_pkey) = self.private_key else {
                    error!("Cannot create client signature - no pkey!");
                    return Err(StatusCode::BadUnexpectedError.into());
                };

                if credentials.certificate().is_null_or_empty() {
                    error!("Cannot sign server certificate because server cert is null");
                    return Err(StatusCode::BadUnexpectedError.into());
                }
                scope.adopt(opcua_crypto::create_signature_data(
                    &client_pkey,
                    scope.child()?,
                    security_policy,
                    credentials.certificate().as_ref(),
                    credentials.nonce(),
                )?)?
            }
        };

        let request = ActivateSessionRequest {
            request_header: channel.make_session_header_until(identity, deadline)?,
            client_signature,
            client_software_certificates: if self.client_software_certificates.is_empty() {
                None
            } else {
                Some(self.client_software_certificates.try_clone(&scope)?)
            },
            locale_ids: if self.locale_ids.is_empty() {
                None
            } else {
                Some(self.locale_ids.try_clone(&scope)?)
            },
            user_identity_token,
            user_token_signature,
        };
        Ok(scope.finish(request))
    }
}

impl UARequest for ActivateSession<'_> {
    type Out = ActivateSessionResponse;

    async fn send<'a>(
        self,
        channel: &'a crate::AsyncSecureChannel,
    ) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let deadline = Instant::now()
                .checked_add(self.header.timeout)
                .ok_or(StatusCode::BadTimeout)?;
            let identity = self.identity.clone();
            let _activation = identity.begin_activation(deadline).await?;
            let credentials = identity.credentials()?;
            channel.make_session_header_until(&identity, deadline)?;
            let mut request = tokio::time::timeout_at(
                deadline.into(),
                self.build_request(channel, &identity, &credentials, deadline),
            )
            .await
            .map_err(|_| StatusCode::BadTimeout)??;
            request.reserve_array::<ActivateSessionRequest>(1)?;
            let response = match channel
                .send_admitted_until(request.map(Into::into), deadline)
                .await
            {
                Ok(response) => response,
                Err(status) => {
                    channel.clear_session_if_current(&identity);
                    return Err(status);
                }
            };
            let result = response
                .try_map(|response| {
                    if let ResponseMessage::ActivateSession(response) = response {
                        tracing::debug!("activate_session success");
                        // trace!("ActivateSessionResponse = {:#?}", response);
                        process_service_result(&response.response_header)?;
                        channel.publish_activation_nonce(
                            &identity,
                            &credentials,
                            &response.server_nonce,
                        )?;
                        Ok(*response)
                    } else {
                        tracing::error!("activate_session failed");
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from);
            if result.is_err() {
                channel.clear_session_if_current(&identity);
            }
            result
        }
        .await
        .map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

#[derive(Debug, Clone)]
/// Close the session by sending a [`CloseSessionRequest`] to the server.
///
/// Note: Avoid using this on an session managed by the [`Session`] type,
/// instead call [`Session::disconnect`].
pub struct CloseSession {
    delete_subscriptions: bool,
    /// The managed lifecycle's original absolute deadline; manual requests retain their relative API.
    deadline: Option<std::time::Instant>,
    header: RequestHeaderBuilder,
}

builder_base!(CloseSession);

impl CloseSession {
    /// Create a new `CloseSession` request.
    ///
    /// Crate private as there is no way to use this safely.
    pub(crate) fn new(
        session: &Session,
        identity: &SessionIdentity,
        deadline: std::time::Instant,
    ) -> Self {
        Self {
            delete_subscriptions: true,
            deadline: Some(deadline),
            header: RequestHeaderBuilder {
                header: session.channel.make_session_close_header(
                    deadline.saturating_duration_since(std::time::Instant::now()),
                    identity,
                ),
                timeout: session.request_timeout,
                session_id: session.session_id(),
            },
        }
    }

    /// Create a new `CloseSession` request.
    pub fn new_manual(
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            delete_subscriptions: true,
            deadline: None,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// Set `DeleteSubscriptions`, indicating to the server whether it should
    /// delete subscriptions immediately or wait for them to expire.
    pub fn delete_subscriptions(mut self, delete_subscriptions: bool) -> Self {
        self.delete_subscriptions = delete_subscriptions;
        self
    }
}

impl UARequest for CloseSession {
    type Out = CloseSessionResponse;

    async fn send<'a>(self, channel: &'a AsyncSecureChannel) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let request = CloseSessionRequest {
                delete_subscriptions: self.delete_subscriptions,
                request_header: self.header.header,
            };
            let response = if let Some(deadline) = self.deadline {
                channel.send_until(request, deadline).await?
            } else {
                channel.send(request, self.header.timeout).await?
            };
            response
                .try_map(|response| {
                    if let ResponseMessage::CloseSession(response) = response {
                        process_service_result(&response.response_header)?;
                        Ok(*response)
                    } else {
                        error!("close_session failed {:?}", response);
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

#[derive(Debug, Clone)]
/// Cancels an outstanding service request by sending a [`CancelRequest`] to the server.
///
/// See OPC UA Part 4 - Services 5.6.5 for complete description of the service and error responses.
pub struct Cancel {
    request_handle: IntegerId,
    header: RequestHeaderBuilder,
}

builder_base!(Cancel);

impl Cancel {
    /// Create a new cancel request, to cancel a running service call.
    pub fn new(request_to_cancel: IntegerId, session: &Session) -> Self {
        Self {
            request_handle: request_to_cancel,
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Create a new cancel request, to cancel a running service call.
    pub fn new_manual(
        request_to_cancel: IntegerId,
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            request_handle: request_to_cancel,
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }
}

impl UARequest for Cancel {
    type Out = CancelResponse;

    async fn send<'a>(self, channel: &'a AsyncSecureChannel) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
            let request = CancelRequest {
                request_header: self.header.header,
                request_handle: self.request_handle,
            };

            let response = channel.send(request, self.header.timeout).await?;
            response
                .try_map(|response| {
                    if let ResponseMessage::Cancel(response) = response {
                        process_service_result(&response.response_header)?;
                        Ok(*response)
                    } else {
                        Err(process_unexpected_response(&response))
                    }
                })
                .map_err(Error::from)
        }
        .await
        .map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

impl Session {
    /// Sends a [`CreateSessionRequest`] to the server, returning the session id of the created
    /// session. A single admitted snapshot retains both returned identifiers for subsequent requests.
    ///
    /// See OPC UA Part 4 - Services 5.6.2 for complete description of the service and error responses.
    ///
    /// # Returns
    ///
    /// * `Ok(SessionIdentity)` - Coherent admitted server session identity
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub(crate) async fn create_session(&self) -> Result<SessionIdentity, Error> {
        CreateSession::new(self).send(&self.channel).await?;
        self.channel.server_session().ok_or_else(|| {
            Error::new(
                StatusCode::BadSessionIdInvalid,
                "CreateSession did not publish an identity",
            )
        })
    }

    /// Sends an [`ActivateSessionRequest`] to the server to activate this session
    ///
    /// See OPC UA Part 4 - Services 5.6.3 for complete description of the service and error responses.
    ///
    /// # Returns
    ///
    /// * `Ok(())` - Success
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub(crate) async fn activate_session(&self) -> Result<(), Error> {
        ActivateSession::new(self)?.send(&self.channel).await?;
        Ok(())
    }

    /// Close the session by sending a [`CloseSessionRequest`] to the server.
    ///
    /// This is not accessible by users, they must instead call `disconnect` to properly close the session.
    pub(crate) async fn close_session(
        &self,
        delete_subscriptions: bool,
        deadline: std::time::Instant,
    ) -> Result<(), Error> {
        let Some(identity) = self.channel.server_session() else {
            return Ok(());
        };
        let request =
            CloseSession::new(self, &identity, deadline).delete_subscriptions(delete_subscriptions);
        request.send(&self.channel).await?;
        if self.channel.clear_session_if_current(&identity) {
            self.invalidate_requests();
        }
        Ok(())
    }

    /// Cancels an outstanding service request by sending a [`CancelRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.6.5 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `request_handle` - Handle to the outstanding request to be cancelled.
    ///
    /// # Returns
    ///
    /// * `Ok(u32)` - Success, number of cancelled requests
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn cancel(&self, request_handle: IntegerId) -> Result<u32, Error> {
        Ok(Cancel::new(request_handle, self)
            .send(&self.channel)
            .await?
            .cancel_count)
    }
}
#[cfg(test)]
#[path = "session/credential_peer_tests.rs"]
mod credential_peer_tests;
