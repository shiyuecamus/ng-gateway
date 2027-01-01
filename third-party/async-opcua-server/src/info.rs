// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Provides server state information, such as status, configuration, running servers and so on.

use ng_gateway_runtime::admission::ByteBudget;

use std::sync::{
    atomic::{AtomicU16, AtomicU8, Ordering},
    Arc,
};

use arc_swap::ArcSwap;
use opcua_nodes::DefaultTypeTree;
use tracing::{debug, error, warn};

use crate::{
    authenticator::Password,
    diagnostics::{ServerDiagnostics, ServerDiagnosticsSummary},
    node_manager::TypeTreeForUser,
};
use opcua_core::{
    comms::url::{hostname_from_url, url_matches_except_host},
    handle::AtomicHandle,
    sync::RwLock,
};
use opcua_crypto::rsa_key::PrivateKey;
use opcua_crypto::{
    legacy_decrypt_secret, verify_x509_identity_token, LegacySecret, SecurityPolicy, X509,
};
use opcua_types::admission::{DecodeScope, Decoded};
use opcua_types::extension_object::ExtensionObject;
use opcua_types::namespaces::NamespaceMap;
use opcua_types::{
    profiles, status_code::StatusCode, ActivateSessionRequest, ApplicationDescription,
    ApplicationType, ByteString, ContextOwned, DateTime, DecodingOptions, EndpointDescription,
    Error, IssuedIdentityToken, LocalizedText, MessageSecurityMode, RegisteredServer,
    ServerState as ServerStateType, SignatureData, TypeLoader, TypeLoaderCollection, UAString,
    UserNameIdentityToken, UserTokenPolicy, UserTokenType, X509IdentityToken,
};
use zeroize::Zeroizing;

use crate::config::{ServerConfig, ServerEndpoint};

use super::{
    authenticator::{AuthManager, UserToken},
    identity_token::{IdentityToken, POLICY_ID_ANONYMOUS},
    OperationalLimits, ServerCapabilities, ANONYMOUS_USER_TOKEN_ID,
};

/// Server state is any configuration associated with the server as a whole that individual sessions might
/// be interested in.
pub struct ServerInfo {
    /// One finite original allocation domain shared by all server associations.
    pub(crate) allocation_budget: ByteBudget,
    /// Application issuer material is shared; user authorization stays with AuthManager.
    pub(crate) certificate_store: Arc<RwLock<opcua_crypto::CertificateStore>>,
    /// The application URI
    pub application_uri: UAString,
    /// The product URI
    pub product_uri: UAString,
    /// The application name
    pub application_name: LocalizedText,
    /// The time the server started
    pub start_time: ArcSwap<DateTime>,
    /// The list of servers (by urn)
    pub servers: Vec<String>,
    /// Server configuration
    pub config: Arc<ServerConfig>,
    /// Server public certificate read from config location or null if there is none
    pub server_certificate: Option<X509>,
    /// Server private key
    pub server_pkey: Option<PrivateKey>,
    /// Operational limits
    pub(crate) operational_limits: OperationalLimits,
    /// Current state
    pub state: ArcSwap<ServerStateType>,
    /// Audit log
    // pub(crate) audit_log: Arc<RwLock<AuditLog>>,
    /// Diagnostic information
    // pub(crate) diagnostics: Arc<RwLock<ServerDiagnostics>>,
    /// Size of the send buffer in bytes
    pub send_buffer_size: usize,
    /// Size of the receive buffer in bytes
    pub receive_buffer_size: usize,
    /// Authenticator to use when verifying user identities, and checking for user access.
    pub authenticator: Arc<dyn AuthManager>,
    /// Structure containing type metadata shared by the entire server.
    pub type_tree: Arc<RwLock<DefaultTypeTree>>,
    /// Wrapper to get a type tree for a specific user.
    pub type_tree_getter: Arc<dyn TypeTreeForUser>,
    /// Generator for subscription IDs.
    pub subscription_id_handle: AtomicHandle,
    /// Generator for monitored item IDs.
    pub monitored_item_id_handle: AtomicHandle,
    /// Generator for secure channel IDs.
    pub secure_channel_id_handle: Arc<AtomicHandle>,
    /// Server capabilities
    pub capabilities: ServerCapabilities,
    /// Service level observer.
    pub service_level: Arc<AtomicU8>,
    /// Currently active local port.
    pub port: AtomicU16,
    /// List of active type loaders
    pub type_loaders: RwLock<TypeLoaderCollection>,
    /// Current server diagnostics.
    pub diagnostics: ServerDiagnostics,
}

impl ServerInfo {
    /// Get the list of endpoints that match the provided filters.
    pub fn endpoints(
        &self,
        endpoint_url: &UAString,
        transport_profile_uris: &Option<Vec<UAString>>,
        scope: &DecodeScope,
    ) -> Result<Option<Vec<EndpointDescription>>, Error> {
        // Filter endpoints based on profile_uris
        debug!(
            "Endpoints requested, transport profile uris {:?}",
            transport_profile_uris
        );
        if let Some(ref transport_profile_uris) = *transport_profile_uris {
            // Note - some clients pass an empty array
            if !transport_profile_uris.is_empty() {
                // As we only support binary transport, the result is None if the supplied profile_uris does not contain that profile
                let found_binary_transport = transport_profile_uris.iter().any(|profile_uri| {
                    profile_uri.as_ref() == profiles::TRANSPORT_PROFILE_URI_BINARY
                });
                if !found_binary_transport {
                    error!(
                        "Client wants to connect with a non binary transport {:#?}",
                        transport_profile_uris
                    );
                    return Ok(None);
                }
            }
        }

        if let Ok(hostname) = hostname_from_url(endpoint_url.as_ref()) {
            if !hostname.eq_ignore_ascii_case(&self.config.tcp_config.host) {
                debug!("Endpoint url \"{}\" hostname supplied by caller does not match server's hostname \"{}\"", endpoint_url, &self.config.tcp_config.host);
            }
            let mut endpoints = scope.vector::<EndpointDescription>(self.config.endpoints.len())?;
            for endpoint in self.config.endpoints.values() {
                endpoints.push(self.new_endpoint_description(endpoint, true, scope)?);
            }
            Ok(Some(endpoints))
        } else {
            warn!("Endpoint url is unrecognized, using default");
            let mut endpoints = scope.vector::<EndpointDescription>(usize::from(
                self.config.default_endpoint().is_some(),
            ))?;
            if let Some(endpoint) = self.config.default_endpoint() {
                endpoints.push(self.new_endpoint_description(endpoint, true, scope)?);
            }
            Ok(Some(endpoints))
        }
    }

    /// Check if the endpoint given by `endpoint_url`, `security_policy`, and `security_mode`
    /// exists on the server.
    pub fn endpoint_exists(
        &self,
        endpoint_url: &str,
        security_policy: SecurityPolicy,
        security_mode: MessageSecurityMode,
    ) -> bool {
        self.config
            .find_endpoint(
                endpoint_url,
                &self.base_endpoint(),
                security_policy,
                security_mode,
            )
            .is_some()
    }

    /// Make matching endpoint descriptions for the specified url.
    /// If none match then None will be passed, therefore if Some is returned it will be guaranteed
    /// to contain at least one result.
    pub fn new_endpoint_descriptions(
        &self,
        endpoint_url: &str,
        scope: &DecodeScope,
    ) -> Result<Option<Vec<EndpointDescription>>, Error> {
        debug!("find_endpoint, url = {}", endpoint_url);
        let base_endpoint_url = self.base_endpoint();
        let mut endpoints = scope.vector::<EndpointDescription>(self.config.endpoints.len())?;
        for endpoint in self.config.endpoints.values() {
            if url_matches_except_host(&endpoint.endpoint_url(&base_endpoint_url), endpoint_url) {
                endpoints.push(self.new_endpoint_description(endpoint, false, scope)?);
            }
        }
        Ok(if endpoints.is_empty() {
            None
        } else {
            Some(endpoints)
        })
    }

    fn resolve_token_policy(
        &self,
        endpoint: &ServerEndpoint,
        token: &UserTokenPolicy,
    ) -> Result<SecurityPolicy, Error> {
        let policy = endpoint.security_policy().resolve_user_token(
            endpoint.message_security_mode(),
            token.token_type,
            token.security_policy_uri.as_ref(),
        )?;
        if token.token_type != UserTokenType::Anonymous
            && policy != SecurityPolicy::None
            && (self.server_certificate.is_none() || self.server_pkey.is_none())
        {
            return Err(Error::new(
                StatusCode::BadCertificateInvalid,
                "Protected user tokens require a matching application certificate and private key",
            ));
        }
        Ok(policy)
    }

    /// Validate the actual authenticator's offers at startup and whenever they are published.
    pub(crate) fn advertised_user_token_policies(
        &self,
        endpoint: &ServerEndpoint,
    ) -> Result<Vec<UserTokenPolicy>, Error> {
        endpoint
            .security_policy()
            .ensure_mode(endpoint.message_security_mode())?;
        let policies = self.authenticator.user_token_policies(endpoint);
        for token in &policies {
            self.resolve_token_policy(endpoint, token)?;
        }
        Ok(policies)
    }

    /// A custom authenticator can offer multiple policies for a single token type.
    fn identity_security_policy(
        &self,
        endpoint: &ServerEndpoint,
        kind: UserTokenType,
        policy_id: &str,
    ) -> Result<SecurityPolicy, Error> {
        let mut matching = self
            .authenticator
            .user_token_policies(endpoint)
            .into_iter()
            .filter(|token| token.token_type == kind && token.policy_id.as_ref() == policy_id);
        let token = matching.next().ok_or_else(|| {
            Error::new(
                StatusCode::BadIdentityTokenRejected,
                "The endpoint did not offer this user token policy",
            )
        })?;
        if matching.next().is_some() {
            return Err(Error::new(
                StatusCode::BadIdentityTokenRejected,
                "Ambiguous user token policy ID",
            ));
        }
        self.resolve_token_policy(endpoint, &token)
    }

    /// Constructs a new endpoint description using the server's info and that in an Endpoint
    fn new_endpoint_description(
        &self,
        endpoint: &ServerEndpoint,
        all_fields: bool,
        scope: &DecodeScope,
    ) -> Result<EndpointDescription, Error> {
        let base_endpoint_url = self.base_endpoint();

        let user_identity_tokens = self.advertised_user_token_policies(endpoint)?;

        // CreateSession doesn't need all the endpoint description
        // and docs say not to bother sending the server and server
        // certificate info.
        let (server, server_certificate) = if all_fields {
            (
                ApplicationDescription {
                    application_uri: self.application_uri.clone(),
                    product_uri: self.product_uri.clone(),
                    application_name: self.application_name.clone(),
                    application_type: self.application_type(),
                    gateway_server_uri: self.gateway_server_uri(),
                    discovery_profile_uri: UAString::null(),
                    discovery_urls: self.discovery_urls(),
                },
                self.server_certificate
                    .as_ref()
                    .map(|certificate| ByteString::copy_from(certificate.as_der(), scope))
                    .transpose()?
                    .unwrap_or_default(),
            )
        } else {
            (
                ApplicationDescription {
                    application_uri: self.application_uri.clone(),
                    product_uri: UAString::null(),
                    application_name: LocalizedText::null(),
                    application_type: self.application_type(),
                    gateway_server_uri: self.gateway_server_uri(),
                    discovery_profile_uri: UAString::null(),
                    discovery_urls: self.discovery_urls(),
                },
                ByteString::null(),
            )
        };

        Ok(EndpointDescription {
            endpoint_url: endpoint.endpoint_url(&base_endpoint_url).into(),
            server,
            server_certificate,
            security_mode: endpoint.message_security_mode(),
            security_policy_uri: UAString::from(endpoint.security_policy().to_uri()),
            user_identity_tokens: Some(user_identity_tokens),
            transport_profile_uri: UAString::from(profiles::TRANSPORT_PROFILE_URI_BINARY),
            security_level: endpoint.security_level,
        })
    }

    /// Get the list of discovery URLs on the server.
    pub fn discovery_urls(&self) -> Option<Vec<UAString>> {
        if self.config.discovery_urls.is_empty() {
            None
        } else {
            Some(
                self.config
                    .discovery_urls
                    .iter()
                    .map(UAString::from)
                    .collect(),
            )
        }
    }

    /// Get the application type, will be `Server`.
    pub fn application_type(&self) -> ApplicationType {
        ApplicationType::Server
    }

    /// Get the gateway server URI.
    pub fn gateway_server_uri(&self) -> UAString {
        UAString::null()
    }

    /// Get the current server state.
    pub fn state(&self) -> ServerStateType {
        **self.state.load()
    }

    /// Check if the server state indicates the server is running.
    pub fn is_running(&self) -> bool {
        self.state() == ServerStateType::Running
    }

    /// Get the base endpoint, i.e. the configured host + current port.
    pub fn base_endpoint(&self) -> String {
        format!(
            "opc.tcp://{}:{}",
            self.config.tcp_config.host,
            self.port.load(Ordering::Relaxed)
        )
    }

    /// Get a representation of this server as a `RegisteredServer` object.
    pub fn registered_server(&self) -> RegisteredServer {
        let server_uri = self.application_uri.clone();
        let product_uri = self.product_uri.clone();
        let gateway_server_uri = self.gateway_server_uri();
        let discovery_urls = self.discovery_urls();
        let server_type = self.application_type();
        let is_online = self.is_running();
        let server_names = Some(vec![self.application_name.clone()]);
        // Server names
        RegisteredServer {
            server_uri,
            product_uri,
            server_names,
            server_type,
            gateway_server_uri,
            discovery_urls,
            semaphore_file_path: UAString::null(),
            is_online,
        }
    }

    /// Authenticates access to an endpoint. The endpoint is described by its path, policy, mode and
    /// the token is supplied in an extension object that must be extracted and authenticated.
    ///
    /// It is possible that the endpoint does not exist, or that the token is invalid / unsupported
    /// or that the token cannot be used with the end point. The return codes reflect the responses
    /// that ActivateSession would expect from a service call.
    pub async fn authenticate_endpoint(
        &self,
        request: &ActivateSessionRequest,
        endpoint_url: &str,
        security_policy: SecurityPolicy,
        security_mode: MessageSecurityMode,
        user_identity_token: ExtensionObject,
        server_nonce: &ByteString,
    ) -> Result<UserToken, Error> {
        security_policy.ensure_mode(security_mode)?;
        let principal = if let Some(endpoint) = self.config.find_endpoint(
            endpoint_url,
            &self.base_endpoint(),
            security_policy,
            security_mode,
        ) {
            // Now validate the user identity token
            match IdentityToken::from(user_identity_token) {
                IdentityToken::None => {
                    error!("User identity token type unsupported");
                    Err(Error::new(
                        StatusCode::BadIdentityTokenInvalid,
                        "User identity token type unsupported",
                    ))
                }
                IdentityToken::ImplicitAnonymous => {
                    self.authenticate_anonymous_token(endpoint, POLICY_ID_ANONYMOUS)
                        .await
                }
                IdentityToken::Anonymous(token) => {
                    self.authenticate_anonymous_token(endpoint, token.policy_id.as_ref())
                        .await
                }
                IdentityToken::UserName(token) => {
                    self.authenticate_username_identity_token(endpoint, &token, server_nonce)
                        .await
                }
                IdentityToken::X509(token) => {
                    self.authenticate_x509_identity_token(
                        endpoint,
                        &token,
                        &request.user_token_signature,
                        server_nonce,
                    )
                    .await
                }
                IdentityToken::IssuedToken(token) => {
                    self.authenticate_issued_identity_token(endpoint, &token, server_nonce)
                        .await
                }
                IdentityToken::Invalid(o) => Err(Error::new(
                    StatusCode::BadIdentityTokenInvalid,
                    format!(
                        "User identity token type {} is unsupported",
                        o.type_name().unwrap_or("None")
                    ),
                )),
            }
        } else {
            Err(Error::new(StatusCode::BadIdentityTokenRejected, format!(
                "Cannot find endpoint that matches path \"{endpoint_url}\", security policy {security_policy:?}, and security mode {security_mode:?}"
            )))
        }?;
        if !principal.is_admitted_by(&self.allocation_budget) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Authenticator returned a foreign principal allocation domain",
            ));
        }
        Ok(principal)
    }

    /// Returns the decoding options of the server
    pub fn decoding_options(&self) -> DecodingOptions<'static> {
        self.config.decoding_options()
    }

    /// Authenticates an anonymous token, i.e. does the endpoint support anonymous access or not
    async fn authenticate_anonymous_token(
        &self,
        endpoint: &ServerEndpoint,
        policy_id: &str,
    ) -> Result<UserToken, Error> {
        if policy_id != POLICY_ID_ANONYMOUS {
            return Err(Error::new(
                StatusCode::BadIdentityTokenInvalid,
                format!(
                    "Token doesn't possess the correct policy id. Got {}, expected {}",
                    policy_id, POLICY_ID_ANONYMOUS
                ),
            ));
        }
        self.authenticator
            .authenticate_anonymous_token(endpoint)
            .await?;

        UserToken::new(ANONYMOUS_USER_TOKEN_ID, &self.allocation_budget)
    }

    /// The token's algorithm must agree with its advertised policy before handling its secret.
    fn decrypt_identity_secret(
        &self,
        token: &impl LegacySecret,
        policy: SecurityPolicy,
        server_nonce: &ByteString,
    ) -> Result<Decoded<Zeroizing<Vec<u8>>>, Error> {
        let expected = if policy == SecurityPolicy::None {
            ""
        } else {
            policy
                .asymmetric_encryption_algorithm()
                .ok_or(StatusCode::BadSecurityPolicyRejected)?
        };
        if token.encryption_algorithm().as_ref() != expected {
            return Err(Error::new(
                StatusCode::BadSecurityPolicyRejected,
                "Identity encryption algorithm does not match the advertised token policy",
            ));
        }
        let scope = DecodeScope::new(&self.allocation_budget);
        if policy == SecurityPolicy::None {
            let secret = token.raw_secret().as_ref();
            let mut bytes = Zeroizing::new(scope.vector::<u8>(secret.len())?);
            bytes.extend_from_slice(secret);
            return Ok(scope.finish(bytes));
        }
        let key = self.server_pkey.as_ref().ok_or_else(|| {
            Error::new(
                StatusCode::BadIdentityTokenInvalid,
                "Encrypted identity token requires a private key",
            )
        })?;
        legacy_decrypt_secret(token, scope, server_nonce.as_ref(), key)
    }

    async fn authenticate_username_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        token: &UserNameIdentityToken,
        server_nonce: &ByteString,
    ) -> Result<UserToken, Error> {
        if !self.authenticator.supports_user_pass(endpoint) {
            return Err(Error::new(
                StatusCode::BadIdentityTokenRejected,
                "Endpoint doesn't support username password tokens",
            ));
        }
        let policy = self.identity_security_policy(
            endpoint,
            UserTokenType::UserName,
            token.policy_id.as_ref(),
        )?;
        if token.user_name.is_empty() {
            return Err(Error::new(
                StatusCode::BadIdentityTokenRejected,
                "User identity token supplied no username",
            ));
        }
        let decrypted = self.decrypt_identity_secret(token, policy, server_nonce)?;
        let token_password = std::str::from_utf8(decrypted.as_slice()).map_err(|_| {
            Error::new(
                StatusCode::BadIdentityTokenInvalid,
                "Invalid identity token",
            )
        })?;
        self.authenticator
            .authenticate_username_identity_token(
                endpoint,
                token.user_name.as_ref(),
                &Password::new(token_password),
                &self.allocation_budget,
            )
            .await
    }

    async fn authenticate_x509_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        token: &X509IdentityToken,
        user_token_signature: &SignatureData,
        server_nonce: &ByteString,
    ) -> Result<UserToken, Error> {
        if !self.authenticator.supports_x509(endpoint) {
            return Err(Error::new(
                StatusCode::BadIdentityTokenRejected,
                "Endpoint doesn't support x509 tokens",
            ));
        }
        let policy = self.identity_security_policy(
            endpoint,
            UserTokenType::Certificate,
            token.policy_id.as_ref(),
        )?;
        let server_certificate = self.server_certificate.as_ref().ok_or_else(|| {
            Error::new(
                StatusCode::BadIdentityTokenInvalid,
                "Server certificate missing, cannot validate X509 tokens",
            )
        })?;
        verify_x509_identity_token(
            &self.certificate_store.read(),
            token,
            DecodeScope::new(&self.allocation_budget),
            user_token_signature,
            policy,
            server_certificate,
            server_nonce.as_ref(),
        )?;
        let signing_cert = X509::from_byte_string(
            &token.certificate_data,
            DecodeScope::new(&self.allocation_budget),
        )?;
        let signing_thumbprint = signing_cert.thumbprint().map_err(|_| {
            Error::new(
                StatusCode::BadIdentityTokenInvalid,
                "Cannot encode signing certificate",
            )
        })?;
        self.authenticator
            .authenticate_x509_identity_token(
                endpoint,
                &signing_thumbprint,
                &self.allocation_budget,
            )
            .await
    }

    async fn authenticate_issued_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        token: &IssuedIdentityToken,
        server_nonce: &ByteString,
    ) -> Result<UserToken, Error> {
        if !self.authenticator.supports_issued_token(endpoint) {
            return Err(Error::new(
                StatusCode::BadIdentityTokenRejected,
                "Endpoint doesn't support issued tokens",
            ));
        }
        let policy = self.identity_security_policy(
            endpoint,
            UserTokenType::IssuedToken,
            token.policy_id.as_ref(),
        )?;
        let decrypted_token = self.decrypt_identity_secret(token, policy, server_nonce)?;
        self.authenticator
            .authenticate_issued_identity_token(
                endpoint,
                decrypted_token.as_slice(),
                &self.allocation_budget,
            )
            .await
    }

    pub(crate) fn initial_encoding_context(&self) -> ContextOwned {
        // The namespace map is populated later, once the session is connected.
        ContextOwned::new(
            NamespaceMap::new(self.allocation_budget.clone()),
            self.type_loaders.read().clone(),
            self.decoding_options(),
        )
    }

    /// Add a type loader to the server.
    /// Note that there is no mechanism to ensure uniqueness,
    /// you should avoid adding the same type loader more than once, it will
    /// work, but there will be a small performance overhead.
    pub fn add_type_loader(&self, type_loader: Arc<dyn TypeLoader>) {
        self.type_loaders.write().add(type_loader);
    }

    /// Convenience method to get the diagnostics summary.
    pub fn summary(&self) -> &ServerDiagnosticsSummary {
        &self.diagnostics.summary
    }

    /* pub(crate) fn raise_and_log<T>(&self, event: T) -> Result<NodeId, ()>
    where
        T: AuditEvent + Event,
    {
        let audit_log = trace_write_lock!(self.audit_log);
        audit_log.raise_and_log(event)
    } */
}

#[cfg(test)]
mod principal_admission_contract_tests {
    use super::*;
    use crate::ServerBuilder;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// The actual authentication return must admit retained principal text/header in its server domain.
    #[tokio::test]
    async fn actual_anonymous_authentication_refuses_full_original_principal_domain_and_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "ng-principal-admission-{}-{stamp}",
            std::process::id()
        ));
        let (server, handle) = ServerBuilder::new_anonymous(
            "principal original domain",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:ng:principal-admission")
        .pki_dir(&directory)
        .create_sample_keypair(false)
        .build()
        .map_err(std::io::Error::other)?;
        let info = Arc::clone(handle.info());
        let budget = info.allocation_budget.clone();
        let uri = info.base_endpoint();
        let endpoint = info
            .config
            .find_endpoint(&uri, &uri, SecurityPolicy::None, MessageSecurityMode::None)
            .ok_or("actual anonymous endpoint is unavailable")?;
        let before = budget.used_bytes();
        let blocker = budget
            .reserve(budget.limit() - before)
            .ok_or("cannot fill principal test domain")?;
        let refused = info
            .authenticate_anonymous_token(endpoint, POLICY_ID_ANONYMOUS)
            .await
            .err()
            .map(|error| error.status());
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(blocker);
        let principal = info
            .authenticate_anonymous_token(endpoint, POLICY_ID_ANONYMOUS)
            .await?;
        let charged = budget.used_bytes() > before;
        assert!(
            principal.is_anonymous(),
            "actual authenticator changed its principal identity"
        );
        drop(principal);
        assert_eq!(budget.used_bytes(), before);
        drop(info);
        drop(handle);
        drop(server);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        std::fs::remove_dir_all(directory)?;
        assert_eq!(
            refused,
            Some(StatusCode::BadEncodingLimitsExceeded),
            "authentication retained a raw principal while its original domain was full"
        );
        assert!(
            charged,
            "authenticated principal escaped original-domain backing admission"
        );
        Ok(())
    }
}

#[cfg(test)]
mod token_policy_tests {
    use super::*;
    use crate::{ServerBuilder, ServerUserToken};
    use opcua_crypto::LegacyEncryptedSecret;
    use std::{error::Error as StdError, path::Path};

    fn builder(path: &Path) -> Result<ServerBuilder, Box<dyn StdError>> {
        let budget = ByteBudget::try_new(
            ByteBudget::control_bytes()? + ContextOwned::DEFAULT_ALLOCATION_BYTES,
        )?;
        Ok(ServerBuilder::new(budget)
            .application_name("Token policy test")
            .application_uri("urn:ng:test:user-token-policy")
            .product_uri("urn:ng:test:user-token-policy")
            .discovery_urls(vec!["opc.tcp://127.0.0.1:4855/".to_owned()])
            .pki_dir(path)
            .add_user_token(
                "operator",
                ServerUserToken::user_pass("fixture", "test-password"),
            ))
    }

    #[tokio::test]
    async fn protected_username_on_none_requires_a_matching_application_identity(
    ) -> Result<(), Box<dyn StdError>> {
        let directory = tempfile::tempdir()?;
        let mut endpoint = ServerEndpoint::new_none("/", &["operator".to_owned()]);
        endpoint.password_security_policy = Some(SecurityPolicy::Basic256Sha256.to_string());
        let result = builder(directory.path())?
            .add_endpoint("test", endpoint)
            .create_sample_keypair(false)
            .build();
        assert!(
            matches!(result, Err(error) if error.contains("Protected user tokens require a matching application certificate and private key"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn username_activation_requires_the_advertised_encryption_algorithm(
    ) -> Result<(), Box<dyn StdError>> {
        let directory = tempfile::tempdir()?;
        let mut builder = builder(directory.path())?.create_sample_keypair(true);
        let basic = SecurityPolicy::Basic256Sha256;
        let pss = SecurityPolicy::Aes256Sha256RsaPss;
        let none = SecurityPolicy::None;
        let cases = [
            ("protected", none, Some(basic)),
            ("inherited", pss, None),
            ("channel-only", basic, Some(none)),
        ];
        for (id, channel, override_policy) in cases {
            let mode = if channel == none {
                MessageSecurityMode::None
            } else {
                MessageSecurityMode::SignAndEncrypt
            };
            let mut endpoint = ServerEndpoint::new("/", channel, mode, &["operator".to_owned()]);
            endpoint.password_security_policy = override_policy.map(|policy| policy.to_string());
            builder = builder.add_endpoint(id, endpoint);
        }
        let (_server, handle) = builder.build().map_err(std::io::Error::other)?;
        let info = handle.info();
        let nonce = opcua_crypto::random::byte_string(32);
        for (id, channel, override_policy) in cases {
            let endpoint = &info.config.endpoints[id];
            let mode = endpoint.message_security_mode();
            let scope = DecodeScope::new(&info.allocation_budget);
            let description = info.new_endpoint_description(endpoint, true, &scope)?;
            let mut offer = description
                .user_identity_tokens
                .and_then(|tokens| {
                    tokens
                        .into_iter()
                        .find(|token| token.token_type == UserTokenType::UserName)
                })
                .ok_or("missing username policy")?;
            assert_eq!(
                offer.security_policy_uri.as_ref(),
                override_policy.map_or("", |policy| policy.to_uri())
            );
            for actual in [basic, pss, none] {
                // Keep the advertised ID while varying how a client encodes the same credential.
                offer.security_policy_uri = actual.to_uri().into();
                let token = ExtensionObject::build(scope.child()?, |scope| {
                    let secret = LegacyEncryptedSecret::encrypt(
                        scope,
                        channel,
                        mode,
                        &offer,
                        nonce.as_ref(),
                        &info.server_certificate,
                        b"test-password",
                    )?;
                    Ok(UserNameIdentityToken {
                        policy_id: secret.policy,
                        user_name: UAString::copy_from("fixture", scope)?,
                        password: secret.secret,
                        encryption_algorithm: secret.encryption_algorithm,
                    })
                })?;
                let result = info
                    .authenticate_endpoint(
                        &ActivateSessionRequest::default(),
                        description.endpoint_url.as_ref(),
                        channel,
                        mode,
                        token,
                        &nonce,
                    )
                    .await;
                if actual == override_policy.unwrap_or(channel) {
                    assert_eq!(result?.as_ref(), "operator");
                } else {
                    assert_eq!(
                        result.err().map(|error| error.status()),
                        Some(StatusCode::BadSecurityPolicyRejected)
                    );
                }
            }
        }
        Ok(())
    }

    struct CustomPolicies;

    impl AuthManager for CustomPolicies {
        fn user_token_policies(&self, _: &ServerEndpoint) -> Vec<UserTokenPolicy> {
            [
                (
                    "first",
                    UserTokenType::Certificate,
                    SecurityPolicy::Basic256Sha256,
                ),
                (
                    "second",
                    UserTokenType::Certificate,
                    SecurityPolicy::Aes256Sha256RsaPss,
                ),
                (
                    "issued",
                    UserTokenType::IssuedToken,
                    SecurityPolicy::Aes128Sha256RsaOaep,
                ),
            ]
            .into_iter()
            .map(|(id, kind, policy)| UserTokenPolicy {
                token_type: kind,
                policy_id: id.into(),
                security_policy_uri: policy.to_uri().into(),
                ..Default::default()
            })
            .collect()
        }
    }

    #[tokio::test]
    async fn custom_authenticator_matches_both_token_type_and_policy_id(
    ) -> Result<(), Box<dyn StdError>> {
        let directory = tempfile::tempdir()?;
        let (_server, handle) = builder(directory.path())?
            .create_sample_keypair(true)
            .add_endpoint("test", ServerEndpoint::new_none("/", &[]))
            .with_authenticator(Arc::new(CustomPolicies))
            .build()
            .map_err(std::io::Error::other)?;
        let info = handle.info();
        let endpoint = &info.config.endpoints["test"];
        assert_eq!(
            info.identity_security_policy(endpoint, UserTokenType::Certificate, "second")?,
            SecurityPolicy::Aes256Sha256RsaPss
        );
        for id in ["x509", "issued"] {
            let token = X509IdentityToken {
                policy_id: id.into(),
                ..Default::default()
            };
            let result = info
                .authenticate_x509_identity_token(
                    endpoint,
                    &token,
                    &SignatureData::null(),
                    &ByteString::null(),
                )
                .await;
            assert_eq!(
                result.err().map(|error| error.status()),
                Some(StatusCode::BadIdentityTokenRejected)
            );
        }
        let token = IssuedIdentityToken {
            policy_id: "issued".into(),
            ..Default::default()
        };
        let result = info
            .authenticate_issued_identity_token(endpoint, &token, &ByteString::null())
            .await;
        assert_eq!(
            result.err().map(|error| error.status()),
            Some(StatusCode::BadSecurityPolicyRejected)
        );
        Ok(())
    }
}
